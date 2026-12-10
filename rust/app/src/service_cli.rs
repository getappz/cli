use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const UNAVAILABLE: &str = "Appz Studio service\n  Status: unavailable on this machine\n  Supported on: Linux with systemd, macOS with launchd, Windows with Task Scheduler";
type Result<T> = std::result::Result<T, String>;
#[path = "service_manager.rs"]
mod manager;
pub(crate) use manager::file_identity;
pub(crate) use manager::space::reclaim_space_shortfall;
pub(crate) use manager::{authorize_node_ownership, begin_trial, validate_trial_snapshot};

pub(crate) fn read(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) if bytes.starts_with(&[255, 254]) => Ok(Some(String::from_utf16_lossy(
            &bytes[2..]
                .chunks_exact(2)
                .map(|p| u16::from_le_bytes([p[0], p[1]]))
                .collect::<Vec<_>>(),
        ))),
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn unit_path() -> Option<PathBuf> {
    let home = env::home_dir()?;
    match env::consts::OS {
        "windows" => {
            let local = env::var_os("LOCALAPPDATA").filter(|x| !x.is_empty())?;
            if ["USERNAME", "USERDOMAIN"]
                .iter()
                .all(|k| env::var_os(k).is_none_or(|x| x.is_empty()))
            {
                return None;
            }
            Some(PathBuf::from(local).join("t3code").join("t3code-task.xml"))
        }
        "macos" => Some(home.join("Library/LaunchAgents/com.t3tools.t3code.service.plist")),
        "linux" => Some(
            env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home.join(".config"))
                .join("systemd/user/t3code.service"),
        ),
        _ => None,
    }
}

fn xml_unescape(v: &str) -> String {
    v.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}
fn unit_home(text: &str) -> Option<PathBuf> {
    if let Some(v) = text
        .lines()
        .find_map(|l| l.strip_prefix("Environment=T3CODE_HOME="))
    {
        let v = v
            .trim()
            .trim_matches('"')
            .replace("%%", "%")
            .replace("\\\"", "\"")
            .replace("\\\\", "\\");
        return Some(v.into());
    }
    let text = xml_unescape(text);
    for pattern in [
        r"<key>T3CODE_HOME</key>\s*<string>([^<]+)</string>",
        r#"<Arguments>[^<]*? "--base-dir" "([^"]+)""#,
    ] {
        if let Some(c) = Regex::new(pattern).unwrap().captures(&text) {
            return Some(PathBuf::from(&c[1]));
        }
    }
    None
}

// Select and change complete assignments, including multi-line quoted values. Comments and
// unrelated settings survive updating one key.
fn env_entries(text: &str) -> Vec<(String, String, std::ops::Range<usize>)> {
    let key = Regex::new(r"^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=[ \t\r]*").unwrap();
    let mut entries = vec![];
    let mut pos = 0;
    while pos < text.len() {
        let tail = &text[pos..];
        let end = tail.find('\n').unwrap_or(tail.len());
        let line = &tail[..end];
        let mut next = end + (end < tail.len()) as usize;
        if let Some(cap) = key.captures(line) {
            let rest = &tail[cap[0].len()..];
            let value = if let Some(q) = rest
                .chars()
                .next()
                .filter(|c| matches!(c, '\'' | '"' | '`'))
            {
                let raw = &rest[1..];
                let end = raw.find(q).unwrap_or(raw.len());
                let consumed = cap[0].len() + 1 + end + usize::from(end < raw.len());
                next = tail[consumed..]
                    .find('\n')
                    .map_or(tail.len(), |v| consumed + v + 1);
                raw[..end].to_owned()
            } else {
                line[cap[0].len()..]
                    .split('#')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_owned()
            };
            entries.push((cap[1].to_owned(), value, pos..pos + next));
        }
        pos += next;
    }
    entries
}

struct Status {
    base: PathBuf,
    unit: Option<PathBuf>,
    definition: Option<String>,
    owner: Option<PathBuf>,
    version: Option<String>,
    variables: HashMap<String, String>,
}
impl Status {
    fn load(base: Option<&str>) -> Result<Self> {
        let state = crate::policy_cli::state_directory(base);
        let base = state
            .parent()
            .ok_or("Cannot resolve the T3 home")?
            .to_owned();
        let unit = unit_path();
        let definition = unit.as_ref().map(|p| read(p)).transpose()?.flatten();
        let owner = definition.as_deref().and_then(unit_home);
        let version = read(&base.join("runtime/service-state.json"))?
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|s| s["activeVersion"].as_str().map(str::to_owned));
        let variables = env_entries(&read(&base.join("service.env"))?.unwrap_or_default())
            .into_iter()
            .map(|(k, v, _)| (k, v))
            .collect();
        Ok(Self {
            base,
            unit,
            definition,
            owner,
            version,
            variables,
        })
    }
    fn installed(&self) -> bool {
        self.definition.is_some()
    }
    fn other(&self) -> Option<&Path> {
        self.owner.as_deref().filter(|&p| {
            p != self.base
                && !fs::canonicalize(p)
                    .ok()
                    .zip(fs::canonicalize(&self.base).ok())
                    .is_some_and(|(a, b)| a == b)
        })
    }
    fn lan(&self) -> Result<bool> {
        match self
            .variables
            .get("T3CODE_LAN")
            .map(|x| x.to_ascii_lowercase())
            .as_deref()
        {
            None => Ok(self.installed() && self.other().is_none()),
            Some("true" | "yes" | "on" | "1") => Ok(true),
            Some("false" | "no" | "off" | "0") => Ok(false),
            Some(v) => Err(format!("Invalid boolean in service.env: T3CODE_LAN={v}")),
        }
    }
    fn inherited(&self) -> bool {
        self.installed()
            && self.other().is_none()
            && !self.variables.contains_key("T3CODE_LAN")
            && !self.variables.contains_key("T3CODE_HOST")
    }
    fn log(&self) -> PathBuf {
        crate::observability::logs_dir(&self.base.join("userdata")).join("boot-service.log")
    }
    fn connect(&self) -> Result<Option<crate::connect_cli::SetupStatus>> {
        crate::connect_cli::setup_status(&self.base.join("userdata")).map_err(|err| err.to_string())
    }
    fn json(&self) -> Result<Value> {
        Ok(
            json!({"service":{"supported":self.unit.is_some(),"installed":self.installed(),"installedVersion":if self.installed(){self.version.as_deref()}else{None},"otherBaseDir":self.other()},"connect":self.connect()?,"lan":{"enabled":self.lan()?,"inheritedDefault":self.inherited(),"hostOverride":self.variables.get("T3CODE_HOST")}}),
        )
    }
}

fn arg(v: &str) -> String {
    if !v.is_empty()
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/:=-".contains(&b))
    {
        v.to_owned()
    } else {
        format!("'{}'", v.replace('\'', "'\\''"))
    }
}
fn hint(command: &str, base: Option<&str>) -> String {
    let mut out = "t3".to_owned();
    if !command.is_empty() {
        out.push(' ');
        out.push_str(command);
    }
    if let Some(base) = base {
        out.push_str(" --base-dir ");
        out.push_str(&arg(base));
    }
    out
}
fn show_status(s: &Status, base: Option<&str>, change_hint: bool) -> Result<()> {
    println!("This machine");
    if let Some(other) = s.other() {
        println!(
            "  Service        installed for another T3 home · {}\n\nPass `--base-dir {}` to manage it.",
            other.display(),
            arg(&other.to_string_lossy())
        );
        return Ok(());
    }
    let service = if s.unit.is_none() {
        "unavailable".into()
    } else if s.installed() {
        format!("installed · t3@{}", s.version.as_deref().unwrap_or(VERSION))
    } else {
        "not installed".into()
    };
    let lan = if let Some(host) = s.variables.get("T3CODE_HOST") {
        format!("overridden · T3CODE_HOST={host}")
    } else if s.inherited() {
        "on · kept from an older install".into()
    } else if s.lan()? {
        "on · pairing code only".into()
    } else {
        "off".into()
    };
    let connect = s.connect()?;
    println!("  {:15}{service}", "Service");
    if let Some(connect) = connect {
        let access = if connect.enabled {
            "on · your T3 account".to_owned()
        } else if connect.revoked {
            format!("off · link revoked. Run `{}`.", hint("connect", base))
        } else {
            "off".to_owned()
        };
        println!("  {:15}{access}", "T3 Connect");
    }
    println!("  {:15}{lan}", "Local network");
    if !s.variables.contains_key("T3CODE_HOST") && s.lan()? {
        println!(
            "\nAnyone on your LAN or tailnet can reach the port. A pairing code is the only lock."
        );
    }
    if s.inherited() {
        println!(
            "Older installs keep LAN access on. Turn it off: `{} --no-lan`.",
            hint("up", base)
        );
    }
    if change_hint {
        println!("\nChange access: `{}`.", hint("up", base));
    }
    Ok(())
}

fn service_status(s: &Status, base: Option<&str>) {
    if s.unit.is_none() {
        println!("{UNAVAILABLE}");
    } else if !s.installed() {
        println!(
            "Appz Studio service\n  Status: not installed\n  Next: Run `{}`.",
            hint("service install", base)
        );
    } else if let Some(other) = s.other() {
        println!(
            "Appz Studio service\n  Status: installed for another T3 home\n  Base dir: {}\n  Next: Pass `--base-dir {}` to manage it.",
            other.display(),
            arg(&other.to_string_lossy())
        );
    } else {
        println!(
            "Appz Studio service\n  Status: installed · t3@{}\n  Unit: {}\n  Logs: {}",
            s.version.as_deref().unwrap_or(VERSION),
            s.unit.as_ref().unwrap().display(),
            s.log().display()
        );
    }
}

struct Options {
    base: Option<String>,
    json: bool,
    yes: bool,
    lan: Option<bool>,
    connect: Option<bool>,
    headless: bool,
    downgrade: bool,
    undo: bool,
}
fn parse(args: &[OsString], command: &str) -> Result<Options> {
    let mut o = Options {
        base: None,
        json: false,
        yes: false,
        lan: None,
        connect: None,
        headless: false,
        downgrade: false,
        undo: false,
    };
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let flag = flag.to_string_lossy();
        let (key, v) = flag
            .split_once('=')
            .map_or((flag.as_ref(), None), |(k, v)| (k, Some(v)));
        let boolean = || -> Result<bool> {
            match v {
                None | Some("true" | "1") => Ok(true),
                Some("false" | "0") => Ok(false),
                Some(value) => Err(format!("Invalid boolean for {key}: {value}")),
            }
        };
        match key {
            "--base-dir" => {
                o.base = Some(
                    v.map(str::to_owned)
                        .or_else(|| {
                            args.next()
                                .filter(|s| !s.to_string_lossy().starts_with("--"))
                                .map(|s| s.to_string_lossy().into_owned())
                        })
                        .ok_or("Missing value for flag --base-dir. Expected: string")?,
                );
            }
            "--json" if command == "status" => o.json = boolean()?,
            "--headless" if command == "up" => o.headless = boolean()?,
            "--yes" if command == "up" || command == "protect" => o.yes = boolean()?,
            "--undo" if command == "protect" => o.undo = boolean()?,
            "--allow-downgrade" if command == "install" || command == "update" => {
                o.downgrade = boolean()?
            }
            "--lan" | "--no-lan" if command == "up" => o.lan = Some((key == "--lan") == boolean()?),
            "--connect" | "--no-connect" if command == "up" => {
                o.connect = Some((key == "--connect") == boolean()?)
            }
            _ => return Err(format!("Unrecognized flag: {key} in command t3 {command}")),
        }
    }
    Ok(o)
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let first = args.first()?.to_str()?;
    if first == "__service-launcher" {
        return Some(match manager::launch(&args[1..]) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        });
    }
    if !matches!(first, "status" | "service" | "up") {
        return None;
    }
    let (command, flags) = if first == "service" {
        if args.len() == 1 {
            print!(
                "{}",
                crate::cli::help(&["service".into(), "--help".into()])?
            );
            return Some(ExitCode::SUCCESS);
        }
        (args[1].to_str()?, &args[2..])
    } else {
        (first, &args[1..])
    };
    Some(match run(first, command, flags) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    })
}

fn run(first: &str, command: &str, flags: &[OsString]) -> Result<()> {
    let o = parse(flags, command)?;
    let base = o.base.as_deref();
    let s = Status::load(base)?;
    match (first, command) {
        ("status", _) if o.json => {
            println!("{}", serde_json::to_string_pretty(&s.json()?).unwrap())
        }
        ("status", _) => return show_status(&s, base, true),
        ("service", "status") => service_status(&s, base),
        ("service", "restart" | "uninstall") if !s.installed() => {
            println!("Appz Studio service is not installed.")
        }
        ("service", "restart" | "uninstall") if s.other().is_some() => {
            let other = s.other().unwrap();
            let (action, verb) = if command == "restart" {
                ("restarted", "restart")
            } else {
                ("removed", "remove")
            };
            println!(
                "The Appz Studio service serves {}, so it was not {action}. Pass `--base-dir {}` to {verb} it.",
                other.display(),
                arg(&other.to_string_lossy())
            );
        }
        ("service", "protect") if !cfg!(target_os = "linux") => {
            println!("Service protection needs Linux with systemd.")
        }
        ("service", "install" | "update" | "restart" | "uninstall") => {
            return manager::change(command, &s, &o);
        }
        ("up", _) => return up(&s, &o),
        ("service", "protect") => return manager::protect(&s, &o),
        _ => return Err(format!("Unsupported service operation: {command}")),
    }
    Ok(())
}

pub(crate) fn connect_setup(base: Option<OsString>, headless: bool) -> ExitCode {
    let mut options = Vec::new();
    if let Some(base) = base {
        options.extend([OsString::from("--base-dir"), base]);
    }
    options.push("--connect".into());
    if headless {
        options.push("--headless".into());
    }
    match run("up", "up", &options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn up(s: &Status, o: &Options) -> Result<()> {
    use std::io::{IsTerminal, Write};
    if let Some(other) = s.other() {
        return Err(format!(
            "The Appz Studio service serves {}. Pass `--base-dir {}` to manage it.",
            other.display(),
            arg(&other.to_string_lossy())
        ));
    }
    let connect_setup = s.connect()?;
    if o.connect == Some(true) && connect_setup.is_none() {
        return Err("T3 Connect is unavailable in this build.".into());
    }
    let connect_before = connect_setup.as_ref().is_some_and(|status| status.enabled);
    let connect = o.connect.unwrap_or(connect_before);
    let connect_changed = connect != connect_before;
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal() && !o.yes;
    let mut lan = o.lan.unwrap_or(s.lan()?);
    if o.connect.is_none() && o.lan.is_none() && !o.yes {
        if interactive {
            print!(
                "Allow LAN and tailnet connections? [{}] ",
                if lan { "Y/n" } else { "y/N" }
            );
            io::stdout().flush().map_err(|e| e.to_string())?;
            let mut answer = String::new();
            if io::stdin()
                .read_line(&mut answer)
                .map_err(|e| e.to_string())?
                == 0
            {
                println!("Nothing changed.");
                return Ok(());
            }
            match answer.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => lan = true,
                "n" | "no" => lan = false,
                "" => {}
                _ => return Err("Expected yes or no.".into()),
            }
        } else if !s.installed() {
            return Err("No terminal. Choose access with --lan, or use --yes for the default. See `t3 up --help`.".into());
        }
    }
    if lan && !s.lan()? {
        if let Some((path, policy)) = crate::policy_cli::installed_policy()? {
            let allowed = policy.pointer("/limits/clients").and_then(Value::as_array);
            if allowed.is_some_and(|list| !list.iter().any(|v| v == "remote")) {
                return Err(format!(
                    "Managed policy at {} does not allow remote clients.",
                    path.display()
                ));
            }
        }
    }
    let changed = lan != s.lan()? || connect_changed;
    let active = s.installed() && s.unit.as_ref().is_some_and(|p| manager::running(p));
    if interactive && changed && active {
        print!("Apply changes and restart? Running agent turns will stop. [Y/n] ");
        io::stdout().flush().map_err(|e| e.to_string())?;
        let mut reply = String::new();
        if io::stdin()
            .read_line(&mut reply)
            .map_err(|e| e.to_string())?
            == 0
            || matches!(reply.trim().to_ascii_lowercase().as_str(), "n" | "no")
        {
            println!("Nothing changed.");
            return Ok(());
        }
    }
    let before = read(&s.base.join("service.env"))?;
    if lan != s.lan()? || s.inherited() {
        let original = before.as_deref().unwrap_or("");
        let mut next = String::new();
        let mut offset = 0;
        for (key, _, range) in env_entries(original) {
            if key == "T3CODE_LAN" {
                next.push_str(&original[offset..range.start]);
                offset = range.end;
            }
        }
        next.push_str(&original[offset..]);
        if !next.is_empty() && !next.ends_with('\n') {
            next.push('\n');
        }
        next.push_str(if lan {
            "T3CODE_LAN=true\n"
        } else {
            "T3CODE_LAN=false\n"
        });
        manager::write(&s.base.join("service.env"), next.as_bytes())?;
    }
    let state_dir = s.base.join("userdata");
    if !connect
        && (connect_before
            || (o.connect == Some(false) && connect_setup.is_some_and(|status| status.revoked)))
    {
        crate::connect_cli::disable_service_connect(&state_dir)?;
    }
    if !s.installed() && !lan && !connect {
        println!(
            "Remote access is off. Run `{}` to use Appz Studio here.",
            hint("", o.base.as_deref())
        );
        return Ok(());
    }
    let mut enabled = None;
    let service_result = (|| {
        if connect_changed && connect {
            enabled = Some(crate::connect_cli::prepare_service_setup(
                &state_dir, o.headless,
            )?);
        }
        if !s.installed() {
            manager::change("install", s, o)
        } else if !active || changed {
            manager::change("restart", s, o)
        } else {
            Ok(())
        }
    })();
    if let Err(e) = service_result {
        if let Some(prior_publish_only) = enabled
            && let Err(error) =
                crate::connect_cli::roll_back_service_connect(&state_dir, prior_publish_only)
        {
            eprintln!("Could not restore T3 Connect settings after the service failed: {error}");
        }
        // Only a previously installed service can still be using the old setting.
        if s.installed() {
            if let Some(before) = before {
                manager::write(&s.base.join("service.env"), before.as_bytes())?;
            } else if s.base.join("service.env").exists() {
                fs::remove_file(s.base.join("service.env")).map_err(|err| err.to_string())?;
            }
        }
        return Err(e);
    }
    let after = Status::load(o.base.as_deref())?;
    println!();
    show_status(&after, o.base.as_deref(), false)?;
    if lan {
        println!(
            "\nRun `{}`. Use the code on your other device.",
            hint("pair", o.base.as_deref())
        );
    } else if !connect {
        println!("\nRemote access is off. Appz Studio still runs here in the background.");
    }
    Ok(())
}
pub(crate) fn owned_for_lifecycle(base: &Path) -> Result<bool> {
    let s = Status::load(Some(base.to_str().ok_or("Invalid home path")?))?;
    manager::is_native_service(&s)
}
pub(crate) fn uninstall_owned(base: &Path) -> Result<()> {
    let b = base.to_str().ok_or("Invalid home path")?;
    let mut opts = parse(&[], "uninstall")?;
    opts.base = Some(b.into());
    let s = Status::load(Some(b))?;
    if manager::is_native_service(&s)? {
        manager::change("uninstall-native", &s, &opts)?
    }
    Ok(())
}
pub(crate) fn owned_version(base: &Path) -> Result<Option<String>> {
    Ok(Status::load(Some(base.to_str().ok_or("Invalid home path")?))?.version)
}

pub(crate) fn activate_native(base: &Path, v: &str, restart: bool) -> Result<()> {
    let b = base.to_str().ok_or("Invalid home path")?;
    let mut opts = parse(&[], "restart")?;
    opts.base = Some(b.into());
    opts.yes = restart;
    let s = Status::load(Some(b))?;
    manager::change_version("activate-native", &s, &opts, Some(v))
}

pub(crate) fn with_stopped(base: &Path, operation: impl FnOnce() -> Result<()>) -> Result<()> {
    manager::with_stopped(base, operation)
}
