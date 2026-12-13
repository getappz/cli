//! `shell.openInEditor`: a port of `resolveEditorLaunch` and `launchEditor`
//! (apps/server/src/process/externalLauncher.ts). Errors are the RPC's tagged error values.
use super::{EDITORS, Host, PLATFORM, Platform, Ran, Spawn, editor_environment, run};
use base64::Engine;
use regex::Regex;
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Command, Stdio},
    sync::LazyLock,
    thread,
    time::Duration,
};

/// What to run. `target` is the path the client asked for, for errors.
#[derive(Debug, PartialEq)]
struct Launch {
    editor: String,
    target: String,
    command: String,
    args: Vec<String>,
    wait: bool,
    detached: bool,
}

struct Position {
    line: Option<u64>,
    column: Option<u64>,
}

struct Request {
    editor: String,
    cwd: String,
    project_root: Option<String>,
    position: Option<Position>,
    reveal: bool,
}

static SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*?):(\d+)(?::(\d+))?$").expect("position pattern"));
static COLLIDES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":\d+(:|$)").expect("collision pattern"));

impl Request {
    fn read(payload: &Value) -> Option<Self> {
        let text = |key: &str| payload[key].as_str().filter(|value| !value.is_empty());
        let number = |value: &Value| match value {
            Value::Null => Some(None),
            value => value.as_u64().filter(|n| *n > 0).map(Some),
        };
        let position = match &payload["position"] {
            Value::Null => None,
            value if value.is_object() => Some(Position {
                line: number(&value["line"])?,
                column: number(&value["column"])?,
            }),
            _ => return None,
        };
        Some(Self {
            editor: text("editor")?.to_owned(),
            cwd: expand(text("cwd")?),
            project_root: payload["projectRoot"]
                .as_str()
                .map(str::trim)
                .filter(|root| !root.is_empty())
                .map(expand),
            position,
            reveal: payload["reveal"] == true,
        })
    }
}

fn expand(path: &str) -> String {
    crate::serve::provider_configuration::expand_home_path(path)
}

/// Whether JavaScript's `Number()` reads this colon segment as a number.
fn numeric(segment: &str) -> bool {
    let segment = segment.trim();
    segment.is_empty()
        || segment == "Infinity"
        || (segment.bytes().any(|b| b.is_ascii_digit()) && segment.parse::<f64>().is_ok())
}

/// `resolveCommandEditorArgs`.
fn editor_args(
    style: &str,
    target: &str,
    is_directory: bool,
    project_root: Option<&str>,
    position: Option<&Position>,
) -> Vec<String> {
    let parsed: Option<(String, String, Option<String>)> = match position {
        None => SUFFIX.captures(target).and_then(|found| {
            let path = found.get(1).filter(|path| !path.is_empty())?;
            Some((
                path.as_str().to_owned(),
                found[2].to_owned(),
                found.get(3).map(|column| column.as_str().to_owned()),
            ))
        }),
        Some(position) => position.line.map(|line| {
            (
                target.to_owned(),
                line.to_string(),
                position.column.map(|column| column.to_string()),
            )
        }),
    };
    let positioned = parsed.as_ref().map_or_else(
        || target.to_owned(),
        |(path, line, column)| match column {
            Some(column) => format!("{path}:{line}:{column}"),
            None => format!("{path}:{line}"),
        },
    );
    match style {
        "goto" => {
            // An existing folder wins over a position: `build:2026` is a legal folder name.
            if is_directory {
                return vec!["--new-window".into(), target.into()];
            }
            // VS Code splits every numeric colon segment, including ones inside the filename.
            if position.is_some() && target.split(':').any(numeric) {
                return vec![target.into()];
            }
            match parsed {
                Some(_) => vec!["--goto".into(), positioned],
                None => vec![target.into()],
            }
        }
        "line-column" => {
            let Some((path, line, column)) = parsed else {
                return vec![target.into()];
            };
            // Only positioned targets get the root: a folder would open as a second project.
            let mut args: Vec<String> = project_root.map(str::to_owned).into_iter().collect();
            args.extend(["--line".into(), line]);
            if let Some(column) = column {
                // JetBrains IDEs count `--column` from 0; targets count columns from 1.
                let column = column.parse::<u64>().unwrap_or(1).saturating_sub(1);
                args.extend(["--column".into(), column.to_string()]);
            }
            args.push(path);
            args
        }
        _ => vec![positioned],
    }
}

/// PowerShell also recognises typographic apostrophes as single-quote delimiters.
fn literal(input: &str) -> String {
    let mut quoted = String::from("'");
    for c in input.chars() {
        quoted.push(c);
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

fn powershell(target: &str, command: String, source: &str) -> Launch {
    let bytes: Vec<u8> = source.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut args: Vec<String> = [
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
    ]
    .map(String::from)
    .into();
    args.push(base64::engine::general_purpose::STANDARD.encode(bytes));
    Launch {
        editor: "file-manager".into(),
        target: target.into(),
        command,
        args,
        wait: false,
        detached: true,
    }
}

fn reveal_source(target: &str, parent: &str) -> String {
    let bytes = parent.as_bytes();
    let drive = bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..] == b":\\";
    let class = if drive { "Drive" } else { "Directory" };
    format!(
        r#"$ProgressPreference = 'SilentlyContinue'; $folderVerb = '{class}', 'Folder' | ForEach-Object {{ $key = "Registry::HKEY_CLASSES_ROOT\$_\shell"; $verb = (Get-ItemProperty -LiteralPath $key -ErrorAction SilentlyContinue).'(default)'; if ($verb -and $verb -ne 'none') {{ $handler = Get-ItemProperty -LiteralPath "$key\$verb\command" -ErrorAction SilentlyContinue; if ($handler.DelegateExecute -ne '{{11dbb47c-a525-400b-9e80-a54615a090c0}}' -and $handler.'(default)' -notmatch '^\s*"?(?:[^"]*[\\/])?explorer\.exe(?:["\s]|$)') {{ $verb }} }} }}; if ($folderVerb) {{ Invoke-Item -LiteralPath {parent} }} else {{ Start-Process 'explorer.exe' -ArgumentList ('/select,"' + {item} + '"') }}"#,
        parent = literal(parent),
        item = literal(target),
    )
}

/// `path.win32.dirname` or `path.posix.dirname`.
fn parent(path: &str, windows: bool) -> String {
    let separators: &[char] = if windows { &['\\', '/'] } else { &['/'] };
    let trimmed = path.trim_end_matches(separators);
    match trimmed.rfind(separators) {
        None if trimmed.is_empty() => path.chars().take(1).collect(),
        None => ".".into(),
        // A root keeps its separator.
        Some(0) => trimmed[..1].into(),
        Some(at) if windows && trimmed[..at].ends_with(':') => trimmed[..=at].into(),
        Some(at) => trimmed[..at].into(),
    }
}

fn windows_root(host: &Host) -> String {
    host.nonempty("SYSTEMROOT")
        .or_else(|| host.nonempty("windir"))
        .unwrap_or(r"C:\Windows")
        .to_owned()
}

fn wsl_path(target: &str, distro: &str) -> String {
    if let Ran::Done(true, out) = run("wslpath", &["-w", target], Duration::from_secs(2))
        && !out.trim().is_empty()
    {
        return out.trim().to_owned();
    }
    let relative = target.trim_start_matches('/').replace('/', "\\");
    if relative.is_empty() {
        format!(r"\\wsl.localhost\{distro}")
    } else {
        format!(r"\\wsl.localhost\{distro}\{relative}")
    }
}

impl Host<'_> {
    fn reveal_launch(&self, target: &str, command: &str) -> Launch {
        let file_manager = |command: &str, args: Vec<String>, wait| Launch {
            editor: "file-manager".into(),
            target: target.into(),
            command: command.into(),
            args,
            wait,
            detached: true,
        };
        match self.platform {
            Platform::Darwin => file_manager("open", vec!["-R".into(), target.into()], true),
            Platform::Win32 => {
                let windows = target.replace('/', "\\");
                let shell = format!(
                    r"{}\System32\WindowsPowerShell\v1.0\powershell.exe",
                    windows_root(self)
                );
                // A detached Windows PowerShell exits 0 without running the command.
                Launch {
                    detached: false,
                    ..powershell(
                        target,
                        shell,
                        &reveal_source(&windows, &parent(&windows, true)),
                    )
                }
            }
            _ => {
                if command == "explorer.exe"
                    && self.windows_host_from_wsl()
                    && let Some(distro) = self.var("WSL_DISTRO_NAME")
                {
                    let folder = wsl_path(&parent(target, false), distro);
                    if self.available("powershell.exe") {
                        let item = wsl_path(target, distro);
                        let source = if item.contains('"') {
                            format!("Invoke-Item -LiteralPath {}", literal(&folder))
                        } else {
                            reveal_source(&item, &folder)
                        };
                        return powershell(target, "powershell.exe".into(), &source);
                    }
                    if self.has_graphical_session() && self.usable_file_manager("xdg-open") {
                        return file_manager("xdg-open", vec![parent(target, false)], false);
                    }
                    return file_manager("explorer.exe", vec![folder], false);
                }
                file_manager(command, vec![parent(target, false)], false)
            }
        }
    }

    /// `resolveEditorLaunch`.
    fn plan(&self, request: &Request) -> Result<Launch, Value> {
        let tagged = |tag: &str| json!({"_tag":tag,"editor":request.editor});
        let Some(editor) = EDITORS.iter().find(|editor| editor.id == request.editor) else {
            return Err(tagged("ExternalLauncherUnknownEditorError"));
        };
        let target = request.cwd.as_str();
        let mut position = request.position.as_ref();
        let literal_position = Position {
            line: None,
            column: None,
        };
        // Zed resolves existing paths before positions, so ambiguous spellings stay literal.
        if editor.id == "zed"
            && let Some(Position {
                line: Some(line),
                column,
            }) = position
        {
            let spelled = match column {
                Some(column) => format!("{target}:{line}:{column}"),
                None => format!("{target}:{line}"),
            };
            if COLLIDES.is_match(target) || self.real(&spelled).exists() {
                position = Some(&literal_position);
            }
        }
        if let Some(commands) = &editor.commands {
            let Some(command) = self.editor_command(editor, commands) else {
                return Err(json!({"_tag":"ExternalLauncherCommandNotFoundError",
                    "editor":editor.id,"command":commands[0]}));
            };
            let base_args = match editor.id.as_str() {
                "kiro" if self.platform != Platform::Linux => false,
                "kiro" => !self
                    .which(&command)
                    .is_some_and(|found| self.kiro_ide(&found)),
                _ => true,
            };
            let mut args = if base_args {
                editor.base_args.clone()
            } else {
                Vec::new()
            };
            args.extend(editor_args(
                &editor.launch_style,
                target,
                editor.launch_style == "goto" && self.real(target).is_dir(),
                request.project_root.as_deref(),
                position,
            ));
            return Ok(Launch {
                editor: editor.id.clone(),
                target: target.into(),
                command,
                args,
                wait: false,
                detached: true,
            });
        }
        let unsupported = || tagged("ExternalLauncherUnsupportedEditorError");
        let command = self
            .file_manager_command()
            .filter(|command| self.usable_file_manager(command))
            .or_else(|| {
                (self.windows_host_from_wsl()
                    && self.has_graphical_session()
                    && self.usable_file_manager("xdg-open"))
                .then_some("xdg-open")
            })
            .ok_or_else(unsupported)?;
        if request.reveal {
            if !self.real(target).exists() {
                return Err(json!({"_tag":"ExternalLauncherRevealTargetMissingError",
                    "editor":editor.id,"target":target}));
            }
            return Ok(self.reveal_launch(target, command));
        }
        if self.platform == Platform::Win32 {
            // ShellExecute honours replacement folder handlers that explorer.exe bypasses.
            let shell = format!(
                r"{}\System32\WindowsPowerShell\v1.0\powershell.exe",
                windows_root(self)
            );
            let source = format!(
                "Invoke-Item -LiteralPath {}",
                literal(&target.replace('/', "\\"))
            );
            return Ok(Launch {
                detached: false,
                ..powershell(target, shell, &source)
            });
        }
        let args = match self.var("WSL_DISTRO_NAME") {
            Some(distro) if command == "explorer.exe" => vec![wsl_path(target, distro)],
            _ => vec![target.to_owned()],
        };
        Ok(Launch {
            editor: editor.id.clone(),
            target: target.into(),
            command: command.into(),
            args,
            wait: false,
            detached: true,
        })
    }

    /// The IDE launcher's `bin` sits beside or in `resources/app`.
    fn kiro_ide(&self, command: &str) -> bool {
        let real = self.real(command);
        let real = std::fs::canonicalize(&real).unwrap_or(real);
        let Some(install) = real.parent().and_then(Path::parent) else {
            return false;
        };
        install.ends_with("resources/app") || install.join("resources/app").exists()
    }
}

/// `launchEditorProcess`.
fn start(host: &Host, launch: &Launch) -> Result<(), Value> {
    let Some(found) = host.which(&launch.command) else {
        return Err(json!({"_tag":"ExternalLauncherCommandNotFoundError",
            "editor":launch.editor,"command":launch.command}));
    };
    // Windows finds only `.exe` by bare name; the resolved file also runs a `.cmd` shim.
    let program = if host.platform == Platform::Win32 {
        found.as_str()
    } else {
        launch.command.as_str()
    };
    let shim = program.to_ascii_lowercase();
    if host.platform == Platform::Win32
        && (shim.ends_with(".cmd") || shim.ends_with(".bat"))
        && launch
            .args
            .iter()
            .any(|arg| arg.chars().any(|c| c.is_ascii_control() || c == '"'))
    {
        return Err(json!({"_tag":"ExternalLauncherUnsupportedTargetError",
            "editor":launch.editor}));
    }
    let failed = |message: String| {
        json!({"_tag":"ExternalLauncherEditorSpawnError","editor":launch.editor,
            "target":launch.target,"command":program,"args":launch.args,
            "cause":{"name":"Error","message":message}})
    };
    let mut command = Command::new(program);
    command
        .args(&launch.args)
        // Inherited, it would make Electron editors run as Node and exit.
        .env_remove("ELECTRON_RUN_AS_NODE")
        .envs(
            ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"]
                .iter()
                .filter_map(|key| Some((*key, host.var(key)?))),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    if launch.detached {
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
    }
    #[cfg(windows)]
    if launch.detached {
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP, as Node's `detached`.
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0000_0208);
    }
    let mut child = command.spawn().map_err(|error| failed(error.to_string()))?;
    if launch.wait {
        let status = child.wait().map_err(|error| failed(error.to_string()))?;
        if !status.success() {
            return Err(failed(format!("{} exited with {status}", launch.command)));
        }
        return Ok(());
    }
    // fire-and-forget: reaps the editor when it exits.
    thread::spawn(move || child.wait());
    Ok(())
}

/// Stock Windows answers "none"; any other verb may be a replacement file manager.
#[cfg(windows)]
fn reveal_with_explorer(host: &Host, launch: &Launch) -> Option<Result<(), Value>> {
    let root = windows_root(host);
    let reg = format!(r"{root}\System32\reg.exe");
    let Ran::Done(true, out) = run(
        &reg,
        &["query", r"HKCR\Directory\shell", "/ve"],
        Duration::from_secs(2),
    ) else {
        return None;
    };
    let stock = out.lines().any(|line| {
        let mut words = line.split_whitespace().rev();
        words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("none"))
            && words.next() == Some("REG_SZ")
    });
    if !stock {
        return None;
    }
    // Explorer parses /select itself, so the argument goes verbatim.
    let explorer = format!(r"{root}\explorer.exe");
    let argument = format!(r#"/select,"{}""#, launch.target.replace('/', "\\"));
    let mut command = Command::new(&explorer);
    std::os::windows::process::CommandExt::raw_arg(&mut command, &argument);
    Some(match command.spawn() {
        Ok(mut child) => {
            // fire-and-forget: reaps Explorer when it exits.
            thread::spawn(move || child.wait());
            Ok(())
        }
        Err(error) => Err(json!({"_tag":"ExternalLauncherEditorSpawnError",
            "editor":"file-manager","target":launch.target,"command":explorer,
            "args":[argument],"cause":{"name":"Error","message":error.to_string()}})),
    })
}

fn reveal_on_linux(host: &Host, target: &str) -> bool {
    const PLAIN: percent_encoding::AsciiSet = percent_encoding::NON_ALPHANUMERIC
        .remove(b'/')
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    let Some(gdbus) = host.which("gdbus") else {
        return false;
    };
    let absolute = std::path::absolute(target).unwrap_or_else(|_| target.into());
    let absolute = absolute.to_string_lossy();
    let uri = percent_encoding::utf8_percent_encode(&absolute, &PLAIN);
    let items = format!(r#"["file://{uri}"]"#);
    matches!(
        run(
            &gdbus,
            &[
                "call",
                "--session",
                "--dest",
                "org.freedesktop.FileManager1",
                "--object-path",
                "/org/freedesktop/FileManager1",
                "--method",
                "org.freedesktop.FileManager1.ShowItems",
                &items,
                "",
            ],
            Duration::from_secs(2),
        ),
        Ran::Done(true, _)
    )
}

/// `launchEditor`. A payload Node's schema would reject is an `Err(None)`.
pub(crate) fn launch(payload: &Value) -> Result<(), Option<Value>> {
    let request = Request::read(payload).ok_or(None)?;
    let env = editor_environment();
    let host = Host {
        platform: PLATFORM,
        env: &env,
        root: None,
        probes: &Spawn,
    };
    let launch = host.plan(&request)?;
    if request.editor == "file-manager" && request.reveal {
        if host.platform == Platform::Linux
            && launch.command == "xdg-open"
            && reveal_on_linux(&host, &request.cwd)
        {
            return Ok(());
        }
        #[cfg(windows)]
        if host.platform == Platform::Win32
            && let Some(revealed) = reveal_with_explorer(&host, &launch)
        {
            return revealed.map_err(Some);
        }
    }
    start(&host, &launch).map_err(Some)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Machine, machine};
    use super::*;

    fn plan(machine: &Machine, payload: Value) -> Result<Launch, Value> {
        machine
            .host()
            .plan(&Request::read(&payload).expect("payload"))
    }

    fn args(machine: &Machine, payload: Value) -> Vec<String> {
        plan(machine, payload).unwrap().args
    }

    fn linux() -> Machine {
        let m = machine(Platform::Linux, &[("PATH", "/bin")]);
        for name in ["cursor", "kiro", "code", "zeditor", "idea"] {
            m.put(&format!("/bin/{name}"));
        }
        m
    }

    /// The argument shapes `externalLauncher.test.ts` expects of Node.
    #[test]
    fn editors_take_positions_as_node_passes_them() {
        let m = linux();
        let open = |editor: &str, cwd: &str| json!({"editor":editor,"cwd":cwd});
        assert_eq!(args(&m, open("vscode", "/w")), ["/w"]);
        assert_eq!(
            args(&m, open("vscode", "/w/a.ts:3:9")),
            ["--goto", "/w/a.ts:3:9"]
        );
        assert_eq!(
            args(&m, open("cursor", "/w/a.ts")),
            ["--classic", "/w/a.ts"]
        );
        assert_eq!(
            args(&m, open("kiro", "/w/a.ts:3")),
            ["ide", "--goto", "/w/a.ts:3"]
        );
        assert_eq!(args(&m, open("zed", "/w/a.ts:3")), ["/w/a.ts:3"]);
        assert_eq!(
            args(&m, open("idea", "/w/a.ts:3:9")),
            ["--line", "3", "--column", "8", "/w/a.ts"]
        );
        assert_eq!(
            args(
                &m,
                json!({"editor":"idea","cwd":"/w/a","projectRoot":"/w","position":{"line":2}})
            ),
            ["/w", "--line", "2", "/w/a"]
        );
        // With `position`, the path is exact: its own colons are not a position.
        assert_eq!(
            args(&m, json!({"editor":"vscode","cwd":"/w/a:1","position":{}})),
            ["/w/a:1"]
        );
        assert_eq!(
            args(
                &m,
                json!({"editor":"zed","cwd":"/w/a:1","position":{"line":4}})
            ),
            ["/w/a:1"]
        );
        m.put("/w/build/file");
        assert_eq!(
            args(&m, open("vscode", "/w/build")),
            ["--new-window", "/w/build"]
        );
    }

    #[test]
    fn a_launch_that_cannot_happen_is_nodes_error() {
        let m = linux();
        assert_eq!(
            plan(&m, json!({"editor":"trae","cwd":"/w"})).unwrap_err(),
            json!({"_tag":"ExternalLauncherCommandNotFoundError","editor":"trae","command":"trae"})
        );
        assert_eq!(
            plan(&m, json!({"editor":"nano","cwd":"/w"})).unwrap_err()["_tag"],
            "ExternalLauncherUnknownEditorError"
        );
        // No desktop session, so no file manager.
        assert_eq!(
            plan(&m, json!({"editor":"file-manager","cwd":"/w"})).unwrap_err()["_tag"],
            "ExternalLauncherUnsupportedEditorError"
        );
        assert!(Request::read(&json!({"editor":"zed","cwd":""})).is_none());
        assert!(Request::read(&json!({"editor":"zed","cwd":"/w","position":{"line":0}})).is_none());
    }

    #[test]
    fn the_file_manager_opens_folders_and_reveals_items() {
        let m = machine(Platform::Darwin, &[("PATH", "/bin")]);
        m.put("/bin/open");
        m.put("/w/a.ts");
        let open = json!({"editor":"file-manager","cwd":"/w/a.ts"});
        assert_eq!(args(&m, open), ["/w/a.ts"]);
        let reveal = json!({"editor":"file-manager","cwd":"/w/a.ts","reveal":true});
        let launch = plan(&m, reveal).unwrap();
        assert!(launch.wait);
        assert_eq!(launch.args, ["-R", "/w/a.ts"]);
        let missing = json!({"editor":"file-manager","cwd":"/w/none","reveal":true});
        assert_eq!(
            plan(&m, missing).unwrap_err()["_tag"],
            "ExternalLauncherRevealTargetMissingError"
        );
    }

    #[test]
    fn windows_reveal_does_not_detach_powershell() {
        let m = machine(Platform::Win32, &[("PATH", "/bin")]);
        assert!(!m.host().reveal_launch("/w/a.ts", "explorer.exe").detached);
    }

    #[test]
    fn windows_paths_are_quoted_for_powershell() {
        assert_eq!(literal("C:\\it's"), "'C:\\it''s'");
        assert_eq!(parent(r"C:\a\b", true), r"C:\a");
        assert_eq!(parent(r"C:\a", true), "C:\\");
        assert_eq!(parent("/a", false), "/");
        assert!(reveal_source("C:\\x", "C:\\").contains("'Drive', 'Folder'"));
        assert!(reveal_source("C:\\a\\x", "C:\\a").contains("{11dbb47c-"));
    }
}
