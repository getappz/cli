//! `availableEditors` and the file-manager reveal fields of `server.getConfig`: a port of
//! `buildAvailableEditors` and its helpers (apps/server/src/process/externalLauncher.ts), the
//! editor lookup of packages/shared/src/editor.ts and the PATH search of
//! packages/shared/src/shell.ts. The editor definitions come from `data/config-defaults.json`,
//! which `scripts/gen_config_defaults.mjs` generates from the Node sources.
//!
//! Only availability is decided here: the launch command, and the Kiro IDE launcher check that
//! only picks its arguments, are left to the launch RPCs. Lookups take the platform, the
//! environment and a file-system root as inputs, as Node's do, so tests can describe any host.
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Condvar, LazyLock, Mutex},
    thread,
    time::{Duration, Instant},
};

type Env = BTreeMap<String, String>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Platform {
    Darwin,
    Win32,
    Linux,
    Other,
}

const PLATFORM: Platform = if cfg!(target_os = "macos") {
    Platform::Darwin
} else if cfg!(windows) {
    Platform::Win32
} else if cfg!(target_os = "linux") {
    Platform::Linux
} else {
    Platform::Other
};

struct Editor {
    id: String,
    label: String,
    /// `None` is the file manager, which has no command.
    commands: Option<Vec<String>>,
    base_args: Vec<String>,
    launch_style: String,
    jetbrains: bool,
}

static EDITORS: LazyLock<Vec<Editor>> = LazyLock::new(|| {
    let text = |value: &Value| value.as_str().expect("editor text").to_owned();
    super::keybindings::DEFAULTS["editors"]
        .as_array()
        .expect("editors")
        .iter()
        .map(|editor| Editor {
            id: text(&editor["id"]),
            label: text(&editor["label"]),
            commands: editor["commands"]
                .as_array()
                .map(|commands| commands.iter().map(text).collect()),
            base_args: editor["baseArgs"]
                .as_array()
                .map(|args| args.iter().map(text).collect())
                .unwrap_or_default(),
            launch_style: text(&editor["launchStyle"]),
            jetbrains: editor["launchStyle"] == "line-column",
        })
        .collect()
});

/// What a probe needs to run a program; tests answer without spawning.
trait Probes {
    /// `<command> --version` exits 0 and, for Zed, starts with "Zed". OpenZFS's event daemon is
    /// also named zed, and the Cursor Agent CLI installs a cursor script that fails without an IDE.
    fn runs_as_editor(&self, command: &str, zed: bool) -> bool;
    /// `xdg-mime query default inode/directory` names a handler.
    fn has_directory_handler(&self) -> bool;
}

struct Spawn;

pub(crate) enum Ran {
    Done(bool, String),
    TimedOut,
    Failed,
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const PROBE_OUTPUT_LIMIT: u64 = 1 << 20;

pub(crate) fn run(command: &str, args: &[&str], limit: Duration) -> Ran {
    let Ok(mut child) = Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Ran::Failed;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Ran::Failed;
    };
    let (send, receive) = std::sync::mpsc::channel();
    // fire-and-forget: ends when the pipe closes, as the probe exits or is killed below.
    thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.take(PROBE_OUTPUT_LIMIT).read_to_end(&mut out);
        let _ = send.send(String::from_utf8_lossy(&out).into_owned());
    });
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // The pipe closes as the probe exits, so a probe that finishes near the deadline
                // still gets a moment for the reader to hand over its output.
                let left = deadline.saturating_duration_since(Instant::now());
                let grace = left.max(Duration::from_millis(250));
                let out = receive.recv_timeout(grace).unwrap_or_default();
                return Ran::Done(status.success(), out);
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Ran::TimedOut;
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Ran::Failed;
            }
        }
    }
}

impl Probes for Spawn {
    fn runs_as_editor(&self, command: &str, zed: bool) -> bool {
        match run(command, &["--version"], PROBE_TIMEOUT) {
            Ran::Done(ok, out) => ok && (!zed || out.starts_with("Zed")),
            // A slow first start after an update must not hide a working Cursor.
            Ran::TimedOut => !zed,
            Ran::Failed => false,
        }
    }

    fn has_directory_handler(&self) -> bool {
        let args = ["query", "default", "inode/directory"];
        matches!(run("xdg-mime", &args, PROBE_TIMEOUT), Ran::Done(true, out) if !out.trim().is_empty())
    }
}

const DEFAULT_WINDOWS_EXTENSIONS: [&str; 4] = [".COM", ".EXE", ".BAT", ".CMD"];

/// `resolveWindowsPathExtensions`: PATHEXT upper-cased, with the key matched case-insensitively.
fn windows_extensions(env: &Env) -> Vec<String> {
    let raw = env
        .get("PATHEXT")
        .or_else(|| {
            env.iter()
                .find_map(|(key, value)| key.eq_ignore_ascii_case("PATHEXT").then_some(value))
        })
        .filter(|raw| !raw.is_empty());
    let mut parsed: Vec<String> = Vec::new();
    for entry in raw.into_iter().flat_map(|raw| raw.split(';')) {
        let entry = entry.trim().to_uppercase();
        let entry = if entry.is_empty() || entry.starts_with('.') {
            entry
        } else {
            format!(".{entry}")
        };
        if !entry.is_empty() && !parsed.contains(&entry) {
            parsed.push(entry);
        }
    }
    if parsed.is_empty() {
        parsed = DEFAULT_WINDOWS_EXTENSIONS.map(String::from).to_vec();
    }
    parsed
}

/// The `path.extname` of `name`: from the last dot of the final segment, none for a leading dot.
fn extension(name: &str) -> &str {
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match file.rfind('.') {
        Some(0) | None => "",
        Some(dot) => &file[dot..],
    }
}

/// The nearest Zed folder names the channel, even below a user named zedpreview.
fn prerelease_zed(path: &str) -> bool {
    let mut folders: Vec<&str> = path.split(['/', '\\']).collect();
    folders.pop();
    folders
        .iter()
        .rev()
        .map(|folder| folder.to_lowercase())
        .find(|folder| folder.contains("zed"))
        .is_some_and(|folder| folder.contains("nightly") || folder.contains("preview"))
}

/// A path under `root` standing in for the absolute `path`, drive letter and backslashes dropped.
fn mapped(root: &Path, path: &str) -> PathBuf {
    let path = path.replace('\\', "/");
    let path = if path.as_bytes().get(1) == Some(&b':') {
        &path[2..]
    } else {
        &path
    };
    root.join(path.trim_start_matches('/'))
}

struct Host<'a> {
    platform: Platform,
    env: &'a Env,
    /// Every path is read as is, or below this directory when set.
    root: Option<&'a Path>,
    probes: &'a dyn Probes,
}

impl Host<'_> {
    fn var(&self, key: &str) -> Option<&str> {
        self.env.get(key).map(String::as_str)
    }

    /// A variable JavaScript would call truthy.
    fn nonempty(&self, key: &str) -> Option<&str> {
        self.var(key).filter(|value| !value.is_empty())
    }

    fn separator(&self) -> &'static str {
        if self.platform == Platform::Win32 {
            "\\"
        } else {
            "/"
        }
    }

    fn join(&self, base: &str, rest: &str) -> String {
        let separator = self.separator();
        let rest = rest.replace('/', separator);
        if base.ends_with(separator) {
            format!("{base}{rest}")
        } else {
            format!("{base}{separator}{rest}")
        }
    }

    fn real(&self, path: &str) -> PathBuf {
        self.root
            .map_or_else(|| PathBuf::from(path), |root| mapped(root, path))
    }

    fn read_dir(&self, path: &str) -> Vec<String> {
        fs::read_dir(self.real(path))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect()
    }

    fn is_executable_file(&self, path: &str, extensions: &[String]) -> bool {
        let real = self.real(path);
        if !fs::metadata(&real).is_ok_and(|meta| meta.is_file()) {
            return false;
        }
        if self.platform == Platform::Win32 {
            let extension = extension(path);
            return !extension.is_empty() && extensions.contains(&extension.to_uppercase());
        }
        can_execute(&real)
    }

    /// `resolveCommandCandidates`: Windows tries the command with each PATHEXT extension.
    fn candidates(&self, command: &str, extensions: &[String]) -> Vec<String> {
        if self.platform != Platform::Win32 {
            return vec![command.to_owned()];
        }
        let mut found: Vec<String> = Vec::new();
        let mut add = |candidate: String| {
            if !found.contains(&candidate) {
                found.push(candidate);
            }
        };
        let current = extension(command);
        if !current.is_empty() && extensions.contains(&current.to_uppercase()) {
            let stem = &command[..command.len() - current.len()];
            let upper = current.to_uppercase();
            add(command.to_owned());
            add(format!("{stem}{upper}"));
            add(format!("{stem}{}", upper.to_lowercase()));
        } else {
            for extension in extensions {
                add(format!("{command}{extension}"));
                add(format!("{command}{}", extension.to_lowercase()));
            }
        }
        found
    }

    /// The matches of a bare command in PATH order: the first only, or all of them.
    fn search(&self, command: &str, all: bool) -> Vec<String> {
        let windows = self.platform == Platform::Win32;
        let extensions = if windows {
            windows_extensions(self.env)
        } else {
            Vec::new()
        };
        let candidates = self.candidates(command, &extensions);
        let path = ["PATH", "Path", "path"]
            .iter()
            .find_map(|key| self.var(key))
            .unwrap_or("");
        let mut seen = HashSet::new();
        let mut matches = Vec::new();
        for entry in path.split(if windows { ';' } else { ':' }) {
            // A raw empty component of a nonempty POSIX PATH is the current directory.
            let entry = match (windows, entry.is_empty() && !path.is_empty()) {
                (false, true) => ".",
                (true, _) => entry.trim().trim_matches('"'),
                _ => entry,
            };
            if entry.is_empty() || !seen.insert(entry) {
                continue;
            }
            let found = candidates
                .iter()
                .map(|candidate| self.join(entry, candidate))
                .find(|path| self.is_executable_file(path, &extensions));
            matches.extend(found);
            if !all && !matches.is_empty() {
                break;
            }
        }
        matches
    }

    /// `resolveCommandPath`: the file a command names, or the first PATH match for a bare one.
    fn which(&self, command: &str) -> Option<String> {
        if command.contains('/') || (self.platform == Platform::Win32 && command.contains('\\')) {
            let extensions = if self.platform == Platform::Win32 {
                windows_extensions(self.env)
            } else {
                Vec::new()
            };
            return self
                .candidates(command, &extensions)
                .into_iter()
                .find(|candidate| self.is_executable_file(candidate, &extensions));
        }
        self.search(command, false).into_iter().next()
    }

    fn available(&self, command: &str) -> bool {
        self.which(command).is_some()
    }

    fn has_editor(&self, editor: &Editor, commands: &[String]) -> bool {
        self.editor_command(editor, commands).is_some()
    }

    /// `resolveEditorCommand`: what to run for this editor.
    fn editor_command(&self, editor: &Editor, commands: &[String]) -> Option<String> {
        let platform = self.platform;
        let zed = editor.id == "zed";
        let prefer_bundle = platform == Platform::Darwin && zed;
        let prefer_zeditor = platform == Platform::Linux && zed;
        let probe_cursor = editor.id == "cursor" && platform != Platform::Win32;
        let probe_zed = zed && platform != Platform::Win32;
        if platform == Platform::Win32 && zed {
            // A stable install wins over a prerelease one that is earlier on PATH.
            let mut first = None;
            for command in commands {
                let matches = self.search(command, true);
                if let Some(stable) = matches.iter().find(|path| !prerelease_zed(path)) {
                    let leads = first.is_none() && matches.first() == Some(stable);
                    return Some(if leads {
                        command.clone()
                    } else {
                        stable.clone()
                    });
                }
                if first.is_none() && !matches.is_empty() {
                    first = Some(command.clone());
                }
            }
            if first.is_some() {
                return first;
            }
        } else if !(prefer_bundle || prefer_zeditor || probe_cursor) {
            for command in commands {
                if let Some(found) = self.which(command) {
                    // Kiro runs the very file that is classified below.
                    return Some(if editor.id == "kiro" {
                        found
                    } else {
                        command.clone()
                    });
                }
            }
        }

        let home = self.nonempty("HOME");
        let names: Vec<&str> = match editor.id.as_str() {
            "vscode" => vec!["Visual Studio Code"],
            "vscode-insiders" => vec!["Visual Studio Code - Insiders"],
            // `Antigravity.app` is the separate Hub, not the IDE.
            "antigravity" => vec!["Antigravity IDE"],
            "idea" => vec![
                "IntelliJ IDEA",
                "IntelliJ IDEA CE",
                "IntelliJ IDEA Ultimate",
            ],
            "pycharm" => vec!["PyCharm", "PyCharm CE"],
            "rider" => vec!["Rider", "JetBrains Rider"],
            _ => vec![editor.label.as_str()],
        };
        let command = commands[0].as_str();
        let jetbrains = editor.jetbrains;
        let mut candidates: Vec<String> = if probe_cursor {
            commands.to_vec()
        } else {
            Vec::new()
        };
        // Toolbox scripts directory and the suffix of its launch scripts.
        let mut toolbox: Option<(String, &str)> = None;

        match platform {
            Platform::Darwin => {
                let mut roots: Vec<String> = home
                    .map(|home| self.join(home, "Applications"))
                    .into_iter()
                    .collect();
                roots.push("/Applications".into());
                for root in roots {
                    // JetBrains Toolbox appends versions to bundle names.
                    let entries = self.read_dir(&root);
                    let mut bundles: Vec<String> =
                        names.iter().map(|name| format!("{name}.app")).collect();
                    for entry in entries {
                        let matches = names.iter().any(|name| {
                            entry == format!("{name}.app") || is_versioned_bundle(&entry, name)
                        });
                        if matches && !bundles.contains(&entry) {
                            bundles.push(entry);
                        }
                    }
                    for bundle in bundles {
                        let contents = self.join(&self.join(&root, &bundle), "Contents");
                        if jetbrains || zed {
                            let launcher = if zed { "cli" } else { command };
                            candidates.push(self.join(&contents, &format!("MacOS/{launcher}")));
                        } else {
                            candidates.push(
                                self.join(&contents, &format!("Resources/app/bin/{command}")),
                            );
                            candidates.push(self.join(&contents, "Resources/app/bin/code"));
                        }
                    }
                }
                if let Some(home) = home.filter(|_| jetbrains) {
                    let dir = self.join(
                        home,
                        "Library/Application Support/JetBrains/Toolbox/scripts",
                    );
                    candidates.push(self.join(&dir, command));
                    toolbox = Some((dir, ""));
                }
            }
            Platform::Win32 => {
                let local = self.nonempty("LOCALAPPDATA");
                let roots: Vec<String> = local
                    .map(|local| self.join(local, "Programs"))
                    .into_iter()
                    .chain(
                        ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
                            .iter()
                            .filter_map(|key| self.nonempty(key).map(String::from)),
                    )
                    .collect();
                if jetbrains {
                    if let Some(local) = local {
                        let dir = self.join(local, "JetBrains/Toolbox/scripts");
                        candidates.push(self.join(&dir, &format!("{command}.cmd")));
                        toolbox = Some((dir, ".cmd"));
                    }
                    for directory in roots
                        .iter()
                        .flat_map(|root| [root.clone(), self.join(root, "JetBrains")])
                    {
                        for entry in self.read_dir(&directory) {
                            if names.iter().any(|name| {
                                entry == *name || entry.starts_with(&format!("{name} "))
                            }) {
                                let bin = self.join(&self.join(&directory, &entry), "bin");
                                candidates.push(self.join(&bin, &format!("{command}64.exe")));
                                candidates.push(self.join(&bin, &format!("{command}.exe")));
                            }
                        }
                    }
                } else {
                    let name = match editor.id.as_str() {
                        "vscode" => "Microsoft VS Code",
                        "vscode-insiders" => "Microsoft VS Code Insiders",
                        _ => editor.label.as_str(),
                    };
                    for root in &roots {
                        let base = self.join(root, name);
                        for sub in [
                            format!("resources/app/bin/{command}.cmd"),
                            "resources/app/bin/code.cmd".into(),
                            format!("bin/{command}.cmd"),
                            "bin/code.cmd".into(),
                        ] {
                            candidates.push(self.join(&base, &sub));
                        }
                        if zed {
                            candidates.push(self.join(&base, "bin/zed.exe"));
                            candidates.push(self.join(&base, "zed.exe"));
                        }
                    }
                }
            }
            Platform::Linux => {
                let mut dirs: Vec<String> = home
                    .map(|home| self.join(home, ".local/bin"))
                    .into_iter()
                    .collect();
                dirs.extend(["/usr/local/bin", "/usr/bin", "/snap/bin"].map(String::from));
                let data_home = self
                    .nonempty("XDG_DATA_HOME")
                    .map(String::from)
                    .or_else(|| home.map(|home| self.join(home, ".local/share")));
                if let Some(data_home) = data_home.filter(|_| jetbrains) {
                    let dir = self.join(&data_home, "JetBrains/Toolbox/scripts");
                    dirs.push(dir.clone());
                    toolbox = Some((dir, ""));
                }
                if prefer_zeditor {
                    // Linux packages use zeditor because OpenZFS owns the zed command.
                    for name in ["zeditor", "zed"] {
                        candidates.push(name.into());
                        candidates.extend(dirs.iter().map(|dir| self.join(dir, name)));
                    }
                } else {
                    for dir in &dirs {
                        candidates.extend(commands.iter().map(|name| self.join(dir, name)));
                    }
                }
            }
            Platform::Other => {}
        }

        if prefer_bundle {
            candidates.extend(commands.iter().cloned());
        }
        if let Some((dir, suffix)) = toolbox {
            // Toolbox names a launch script `idea1`, `idea2`, ... while `idea` is taken.
            for entry in self.read_dir(&dir) {
                let number = entry
                    .strip_prefix(command)
                    .and_then(|rest| rest.strip_suffix(suffix))
                    .filter(|number| {
                        !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
                    });
                if number.is_some() {
                    candidates.push(self.join(&dir, &entry));
                }
            }
        }

        let mut rejected = HashSet::new();
        for candidate in &candidates {
            // An earlier PATH entry can hold OpenZFS zed or the Cursor Agent CLI's cursor script.
            let matches = if (probe_zed || probe_cursor) && candidate == command {
                self.search(candidate, true)
            } else {
                self.which(candidate).into_iter().collect()
            };
            for resolved in &matches {
                if rejected.contains(resolved) {
                    continue;
                }
                let probed = probe_cursor
                    || (probe_zed && candidate.rsplit(['/', '\\']).next() == Some("zed"));
                if probed && !self.probes.runs_as_editor(resolved, probe_zed) {
                    rejected.insert(resolved.clone());
                    continue;
                }
                return Some(if matches.first() == Some(resolved) {
                    candidate.clone()
                } else {
                    resolved.clone()
                });
            }
        }
        None
    }

    fn windows_host_from_wsl(&self) -> bool {
        self.platform == Platform::Linux
            && (self.var("WSL_DISTRO_NAME").is_some() || self.var("WSL_INTEROP").is_some())
            && self.var("SSH_CONNECTION").is_none()
            && self.var("SSH_TTY").is_none()
            && self.var("container").is_none()
    }

    fn has_graphical_session(&self) -> bool {
        ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|key| self.var(key).is_some_and(|value| !value.trim().is_empty()))
    }

    fn wsl_distro(&self) -> bool {
        self.var("WSL_DISTRO_NAME")
            .is_some_and(|name| !name.trim().is_empty())
    }

    fn file_manager_command(&self) -> Option<&'static str> {
        match self.platform {
            Platform::Darwin => Some("open"),
            Platform::Win32 => Some("explorer"),
            _ if self.windows_host_from_wsl() => self.wsl_distro().then_some("explorer.exe"),
            _ => self.has_graphical_session().then_some("xdg-open"),
        }
    }

    /// `isUsableFileManagerCommand`: xdg-open needs an inode/directory handler or detached
    /// launches silently fail.
    fn usable_file_manager(&self, command: &str) -> bool {
        self.available(command)
            && (command != "xdg-open"
                || (self.available("xdg-mime") && self.probes.has_directory_handler()))
    }

    /// `resolveUsableFileManagerCommand` is defined: WSL may lack Explorer on PATH or a distro
    /// name while WSLg still offers a Linux file manager.
    fn has_file_manager(&self) -> bool {
        self.file_manager_command()
            .is_some_and(|command| self.usable_file_manager(command))
            || (self.windows_host_from_wsl()
                && self.has_graphical_session()
                && self.usable_file_manager("xdg-open"))
    }

    fn reveal_kind(&self) -> Option<&'static str> {
        match self.platform {
            Platform::Darwin => Some("finder"),
            Platform::Win32 => {
                let root = ["SYSTEMROOT", "windir"]
                    .iter()
                    .find_map(|key| self.nonempty(key));
                let powershell = format!(
                    "{}\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
                    root.unwrap_or("C:\\Windows")
                );
                self.available(&powershell).then_some("file-explorer")
            }
            _ if self.windows_host_from_wsl() => {
                if self.wsl_distro()
                    && self.available("explorer.exe")
                    && self.available("powershell.exe")
                {
                    Some("file-explorer")
                } else {
                    (self.has_graphical_session() && self.usable_file_manager("xdg-open"))
                        .then_some("files")
                }
            }
            _ => self.has_graphical_session().then_some("files"),
        }
    }

    /// `buildAvailableEditors` plus `resolveEditorConfig` (apps/server/src/ws.ts).
    fn discover(&self) -> Value {
        let available: Vec<&str> = EDITORS
            .iter()
            .filter(|editor| match &editor.commands {
                Some(commands) => self.has_editor(editor, commands),
                None => self.has_file_manager(),
            })
            .map(|editor| editor.id.as_str())
            .collect();
        let kind = available
            .contains(&"file-manager")
            .then(|| self.reveal_kind())
            .flatten();
        let mut config = json!({"availableEditors": available});
        if let Some(kind) = kind {
            config["shellRevealInFileManager"] = true.into();
            config["shellRevealInFileManagerKind"] = kind.into();
        }
        config
    }
}

/// `canExecuteFile`: `access(X_OK)`.
#[cfg(unix)]
fn can_execute(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes())
        // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
        .is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0)
}

#[cfg(not(unix))]
fn can_execute(_: &Path) -> bool {
    true
}

/// Prefix-only matches could select Insiders when resolving stable VS Code.
fn is_versioned_bundle(entry: &str, name: &str) -> bool {
    entry
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix(' '))
        .and_then(|rest| rest.strip_suffix(".app"))
        .is_some_and(|version| {
            version.starts_with(|c: char| c.is_ascii_digit())
                && version.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
}

const EDITOR_ENV: &[&str] = &[
    // Browser launch environment.
    "SYSTEMROOT",
    "windir",
    "WSL_DISTRO_NAME",
    "WSL_INTEROP",
    "SSH_CONNECTION",
    "SSH_TTY",
    "container",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    // Command lookup environment.
    "PATH",
    "Path",
    "path",
    "PATHEXT",
    "HOME",
    "LOCALAPPDATA",
    "ProgramFiles",
    "ProgramW6432",
    "XDG_DATA_HOME",
    "ProgramFiles(x86)",
];

/// The desktop environment imported into the systemd user manager, which a boot service misses.
/// The JSON carries values raw, unlike `systemctl show-environment`'s `$'...'` quoting.
fn parse_session_environment(output: &str) -> Env {
    let json = serde_json::from_str::<Value>(output).unwrap_or_default();
    let lines: Option<Vec<&str>> = json["data"]
        .as_array()
        .and_then(|lines| lines.iter().map(Value::as_str).collect());
    lines
        .into_iter()
        .flatten()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"]
                .contains(&key)
                .then(|| (key.to_owned(), value.to_owned()))
        })
        .collect()
}

/// `readEditorEnv`: editors and the file manager open on the desktop session.
fn editor_environment() -> Env {
    let mut env: Env = EDITOR_ENV
        .iter()
        .filter_map(|key| {
            let value = std::env::var_os(key)?;
            Some((key.to_string(), value.to_string_lossy().into_owned()))
        })
        .collect();
    let graphical = Host {
        platform: PLATFORM,
        env: &env,
        root: None,
        probes: &Spawn,
    }
    .has_graphical_session();
    if PLATFORM == Platform::Linux && !graphical {
        let args = [
            "--user",
            "--json=short",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Environment",
        ];
        if let Ran::Done(_, output) = run("busctl", &args, PROBE_TIMEOUT) {
            env.extend(parse_session_environment(&output));
        }
    }
    env
}

fn scan() -> Value {
    let env = editor_environment();
    Host {
        platform: PLATFORM,
        env: &env,
        root: None,
        probes: &Spawn,
    }
    .discover()
}

/// A value rescanned in the background once older than its TTL, as Node's stale-while-revalidate
/// cache: callers get the old value meanwhile, and the first caller waits for the first scan.
pub(super) struct Cache {
    slot: Mutex<Slot>,
    done: Condvar,
    /// What a caller gets before the first scan answers, or after one that panicked.
    empty: fn() -> Value,
}

struct Slot {
    value: Option<(Instant, Value)>,
    scanning: bool,
}

impl Cache {
    pub(super) const fn new(empty: fn() -> Value) -> Self {
        Self {
            empty,
            slot: Mutex::new(Slot {
                value: None,
                scanning: false,
            }),
            done: Condvar::new(),
        }
    }

    pub(super) fn get(
        &'static self,
        ttl: Duration,
        first_wait: Duration,
        scan: fn() -> Value,
    ) -> Value {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        let stale = slot
            .value
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= ttl);
        if stale && !slot.scanning {
            slot.scanning = true;
            // fire-and-forget: it stores its result (even after a panic), and a probe that hangs is
            // killed after 2 s.
            thread::spawn(move || {
                // A panicking scan stores nothing found, retried after the TTL, so `scanning` resets.
                let value = std::panic::catch_unwind(scan).unwrap_or_else(|_| (self.empty)());
                let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
                *slot = Slot {
                    value: Some((Instant::now(), value)),
                    scanning: false,
                };
                self.done.notify_all();
            });
        }
        let (slot, _) = self
            .done
            .wait_timeout_while(slot, first_wait, |slot| slot.value.is_none())
            .unwrap_or_else(|e| e.into_inner());
        slot.value
            .as_ref()
            .map_or_else(self.empty, |(_, value)| value.clone())
    }
}

static CACHE: Cache = Cache::new(no_editors);

fn no_editors() -> Value {
    json!({"availableEditors": []})
}

/// The fields `server.getConfig` carries for opening editors: `availableEditors`, and the
/// file-manager reveal capability when there is a file manager to reveal in. A scan the first
/// caller outwaits (Node's 5 s config discovery timeout) reports no editors, and the next call
/// has them.
/// `resolveCommandPath` against this server's PATH.
pub(super) fn command_path(command: &str) -> Option<String> {
    command_path_with(command, None)
}

/// `resolveCommandPath` against `path`, or this server's PATH without one.
pub(crate) fn command_path_with(command: &str, path: Option<&str>) -> Option<String> {
    let mut env: Env = ["PATH", "Path", "path", "PATHEXT"]
        .iter()
        .filter_map(|key| {
            let value = std::env::var_os(key)?;
            Some((key.to_string(), value.to_string_lossy().into_owned()))
        })
        .collect();
    if let Some(path) = path {
        env.insert("PATH".to_owned(), path.to_owned());
    }
    let found = Host {
        platform: PLATFORM,
        env: &env,
        root: None,
        probes: &Spawn,
    }
    .which(command)?;
    if command.contains('/') || (cfg!(windows) && command.contains('\\')) {
        return Some(found);
    }
    // A relative or empty PATH entry matched in T3's folder, and the caller may run it elsewhere.
    let found = std::path::absolute(&found).ok()
        .and_then(|path| path.into_os_string().into_string().ok())
        .unwrap_or(found);
    if cfg!(windows) {
        return Some(listed_spelling(&found).unwrap_or(found));
    }
    Some(found)
}

/// Node lists the folder of a PATH match and returns the file's own spelling, not PATHEXT's.
fn listed_spelling(found: &str) -> Option<String> {
    let path = Path::new(found);
    let name = path.file_name()?.to_str()?;
    let listed = fs::read_dir(path.parent()?).ok()?.flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .find(|listed| listed.eq_ignore_ascii_case(name))?;
    path.with_file_name(listed).into_os_string().into_string().ok()
}

pub(super) fn config() -> Value {
    CACHE.get(Duration::from_secs(60), Duration::from_secs(5), scan)
}

mod launch;
pub(super) use launch::launch;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_relative_path_entry_matches_as_an_absolute_path() {
        // The test's working folder stands in for T3's; the agent runs somewhere else.
        let dir = tempfile::tempdir_in(".").unwrap();
        let file = if cfg!(windows) { "t3-relative.cmd" } else { "t3-relative" };
        let tool = dir.path().join(file);
        fs::write(&tool, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let entry = dir.path().file_name().unwrap().to_str().unwrap();
        let found = command_path_with("t3-relative", Some(entry)).unwrap();
        assert!(Path::new(&found).is_absolute(), "{found}");
        assert!(Path::new(&found).is_file(), "{found}");
    }

    /// Probe answers by resolved path (exactly as the lookup spells it); the paths asked about
    /// are recorded.
    #[derive(Default)]
    struct Stub {
        rejects: Vec<&'static str>,
        handler: bool,
        asked: RefCell<Vec<String>>,
    }

    impl Probes for Stub {
        fn runs_as_editor(&self, command: &str, _: bool) -> bool {
            self.asked.borrow_mut().push(command.to_owned());
            !self.rejects.contains(&command)
        }

        fn has_directory_handler(&self) -> bool {
            self.handler
        }
    }

    pub(super) struct Machine {
        root: tempfile::TempDir,
        platform: Platform,
        env: Env,
        probes: Stub,
    }

    pub(super) fn machine(platform: Platform, env: &[(&str, &str)]) -> Machine {
        Machine {
            root: tempfile::tempdir().unwrap(),
            platform,
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            probes: Stub {
                handler: true,
                ..Stub::default()
            },
        }
    }

    impl Machine {
        /// An (executable) file at an absolute path of the described machine.
        pub(super) fn put(&self, path: &str) {
            let real = mapped(self.root.path(), path);
            fs::create_dir_all(real.parent().unwrap()).unwrap();
            fs::write(&real, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        pub(super) fn host(&self) -> Host<'_> {
            Host {
                platform: self.platform,
                env: &self.env,
                root: Some(self.root.path()),
                probes: &self.probes,
            }
        }

        fn editors(&self) -> Vec<String> {
            self.host().discover()["availableEditors"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap().to_owned())
                .collect()
        }
    }

    #[test]
    fn editor_definitions_come_from_node() {
        let ids: Vec<_> = EDITORS.iter().map(|editor| editor.id.as_str()).collect();
        assert_eq!(ids.first(), Some(&"cursor"));
        assert!(ids.contains(&"webstorm") && ids.contains(&"devin"));
        let zed = EDITORS.iter().find(|editor| editor.id == "zed").unwrap();
        assert_eq!(
            zed.commands.as_deref(),
            Some(&["zed".to_owned(), "zeditor".to_owned()][..])
        );
        let file_manager = EDITORS
            .iter()
            .find(|editor| editor.id == "file-manager")
            .unwrap();
        assert!(file_manager.commands.is_none());
        let idea = EDITORS.iter().find(|editor| editor.id == "idea").unwrap();
        assert!(idea.jetbrains && !zed.jetbrains);
    }

    #[test]
    fn a_command_on_path_makes_its_editor_available() {
        let m = machine(Platform::Linux, &[("PATH", "/missing:/bin:/other")]);
        assert!(m.editors().is_empty());
        m.put("/bin/code");
        m.put("/other/codium");
        m.put("/bin/codeX");
        assert_eq!(m.editors(), ["vscode", "vscodium"]);
        // The first command to resolve is enough; devin's name is not an alias of another's.
        m.put("/bin/antigravity-ide");
        assert!(m.editors().contains(&"antigravity".to_owned()));
        assert!(!m.editors().contains(&"devin".to_owned()));
    }

    #[test]
    fn an_empty_path_finds_nothing_but_explicit_fallback_locations() {
        let m = machine(Platform::Linux, &[("PATH", ""), ("HOME", "/home/u")]);
        m.put("/bin/code");
        assert!(m.editors().is_empty());
        m.put("/home/u/.local/bin/code");
        assert_eq!(m.editors(), ["vscode"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_execute_permission_is_not_a_command() {
        use std::os::unix::fs::PermissionsExt;
        let m = machine(Platform::Linux, &[("PATH", "/bin")]);
        m.put("/bin/code");
        let real = mapped(m.root.path(), "/bin/code");
        fs::set_permissions(&real, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(m.editors().is_empty());
        // A directory of that name is no command either.
        fs::remove_file(&real).unwrap();
        fs::create_dir(&real).unwrap();
        assert!(m.editors().is_empty());
    }

    #[test]
    fn windows_commands_resolve_through_pathext_case_insensitively() {
        let path = "C:\\one;  \"C:\\quoted dir\" ;C:\\two";
        let m = machine(Platform::Win32, &[("Path", path)]);
        m.put("C:\\quoted dir\\code.CMD");
        m.put("C:\\two\\codium.cmd");
        m.put("C:\\two\\zed.txt");
        m.put("C:\\two\\code-insiders");
        assert_eq!(m.editors(), ["vscode", "vscodium"]);

        // PATHEXT is found under any spelling, upper-cased, and limits what is a command.
        let mut m = machine(
            Platform::Win32,
            &[("Path", "C:\\two"), ("pathext", "exe; .Cmd ;;")],
        );
        m.put("C:\\two\\code.cmd");
        m.put("C:\\two\\codium.bat");
        assert_eq!(m.editors(), ["vscode"]);
        m.env.insert("pathext".into(), ".EXE".into());
        assert!(m.editors().is_empty());
        // An empty PATHEXT means the defaults.
        m.env.insert("pathext".into(), String::new());
        assert_eq!(m.editors(), ["vscode", "vscodium"]);
    }

    #[test]
    fn windows_extensions_are_normalised() {
        let env = |value: &str| Env::from([("PATHEXT".to_owned(), value.to_owned())]);
        assert_eq!(
            windows_extensions(&Env::new()),
            [".COM", ".EXE", ".BAT", ".CMD"]
        );
        assert_eq!(
            windows_extensions(&env(" ; ")),
            [".COM", ".EXE", ".BAT", ".CMD"]
        );
        assert_eq!(windows_extensions(&env("exe;.EXE;.ps1;")), [".EXE", ".PS1"]);
        assert_eq!(extension("C:\\a.b\\code"), "");
        assert_eq!(extension("C:\\a\\code.CMD"), ".CMD");
        assert_eq!(extension(".hidden"), "");
        assert_eq!(extension("a.tar.gz"), ".gz");
    }

    #[test]
    fn windows_finds_editors_in_program_folders() {
        let m = machine(
            Platform::Win32,
            &[
                ("PATH", ""),
                ("LOCALAPPDATA", "C:\\Users\\u\\AppData\\Local"),
                ("ProgramFiles", "C:\\Program Files"),
                ("ProgramFiles(x86)", ""),
            ],
        );
        m.put("C:\\Users\\u\\AppData\\Local\\Programs\\Microsoft VS Code\\bin\\code.cmd");
        m.put("C:\\Program Files\\Microsoft VS Code Insiders\\resources\\app\\bin\\code.cmd");
        m.put("C:\\Program Files\\Zed\\zed.exe");
        m.put("C:\\Program Files\\Cursor\\bin\\code.cmd");
        assert_eq!(m.editors(), ["cursor", "vscode", "vscode-insiders", "zed"]);
        // Windows never probes: it has no OpenZFS and cursor does not need an IDE there.
        assert!(m.probes.asked.borrow().is_empty());
    }

    #[test]
    fn jetbrains_toolbox_and_install_folders_on_windows() {
        let env = [
            ("PATH", ""),
            ("LOCALAPPDATA", "C:\\Users\\u\\AppData\\Local"),
            ("ProgramW6432", "D:\\Apps"),
        ];
        let toolbox = "C:\\Users\\u\\AppData\\Local\\JetBrains\\Toolbox\\scripts";
        let m = machine(Platform::Win32, &env);
        m.put(&format!("{toolbox}\\webstorm.cmd"));
        // Toolbox numbers a second install's script while the first holds the plain name.
        m.put(&format!("{toolbox}\\goland12.cmd"));
        m.put(&format!("{toolbox}\\rider.cmd.bak"));
        m.put(&format!("{toolbox}\\clion1x.cmd"));
        m.put(&format!("{toolbox}\\clionpro.cmd"));
        m.put("D:\\Apps\\JetBrains\\IntelliJ IDEA 2026.1\\bin\\idea64.exe");
        m.put("D:\\Apps\\PyCharm CE 2026.1\\bin\\pycharm.exe");
        m.put("D:\\Apps\\PyCharmer\\bin\\pycharm64.exe");
        assert_eq!(m.editors(), ["idea", "goland", "pycharm", "webstorm"]);
    }

    #[test]
    fn jetbrains_toolbox_scripts_on_macos_and_linux() {
        let mac = machine(Platform::Darwin, &[("PATH", ""), ("HOME", "/Users/u")]);
        let scripts = "/Users/u/Library/Application Support/JetBrains/Toolbox/scripts";
        mac.put(&format!("{scripts}/idea2"));
        mac.put(&format!("{scripts}/rubymine"));
        mac.put(&format!("{scripts}/rustrover3x"));
        mac.put(&format!("{scripts}/datagrip.sh"));
        assert_eq!(mac.editors(), ["idea", "rubymine"]);

        let linux = machine(Platform::Linux, &[("PATH", ""), ("HOME", "/home/u")]);
        linux.put("/home/u/.local/share/JetBrains/Toolbox/scripts/idea1");
        linux.put("/home/u/.local/share/JetBrains/Toolbox/scripts/phpstorm");
        assert_eq!(linux.editors(), ["idea", "phpstorm"]);
        // XDG_DATA_HOME moves the Toolbox directory; an empty one does not.
        let mut moved = machine(
            Platform::Linux,
            &[
                ("PATH", ""),
                ("HOME", "/home/u"),
                ("XDG_DATA_HOME", "/data"),
            ],
        );
        moved.put("/data/JetBrains/Toolbox/scripts/clion");
        moved.put("/home/u/.local/share/JetBrains/Toolbox/scripts/goland");
        assert_eq!(moved.editors(), ["clion"]);
        moved.env.insert("XDG_DATA_HOME".into(), String::new());
        assert_eq!(moved.editors(), ["goland"]);
        // Without a home there is nowhere to look, and PATH still works.
        let bare = machine(Platform::Linux, &[("PATH", "/bin")]);
        bare.put("/bin/idea");
        bare.put("/home/u/.local/share/JetBrains/Toolbox/scripts/goland");
        assert_eq!(bare.editors(), ["idea"]);
    }

    #[test]
    fn macos_bundles_match_on_the_name_boundary_only() {
        let m = machine(Platform::Darwin, &[("PATH", ""), ("HOME", "/Users/u")]);
        m.put("/Users/u/Applications/WebStormHelper.app/Contents/MacOS/webstorm");
        m.put("/Applications/WebStorm Beta.app/Contents/MacOS/webstorm");
        m.put("/Applications/Visual Studio Code - Insiders.app/Contents/Resources/app/bin/code");
        assert_eq!(m.editors(), ["vscode-insiders"]);
        m.put("/Applications/WebStorm 2026.2.app/Contents/MacOS/webstorm");
        m.put("/Users/u/Applications/IntelliJ IDEA 2026.1.4.app/Contents/MacOS/idea");
        assert_eq!(m.editors(), ["vscode-insiders", "idea", "webstorm"]);
        m.put("/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code");
        assert_eq!(
            m.editors(),
            ["vscode", "vscode-insiders", "idea", "webstorm"]
        );
    }

    #[test]
    fn versioned_bundle_names() {
        assert!(is_versioned_bundle("WebStorm 2026.2.app", "WebStorm"));
        assert!(is_versioned_bundle("Rider 9.app", "Rider"));
        assert!(!is_versioned_bundle("WebStorm.app", "WebStorm"));
        assert!(!is_versioned_bundle("WebStorm Beta.app", "WebStorm"));
        assert!(!is_versioned_bundle("WebStorm .1.app", "WebStorm"));
        assert!(!is_versioned_bundle("WebStorm 2026.2", "WebStorm"));
        assert!(!is_versioned_bundle("A .app", "A"));
    }

    #[test]
    fn zed_is_zed_or_zeditor_and_never_the_openzfs_daemon() {
        let mut m = machine(
            Platform::Linux,
            &[("PATH", "/bin:/later"), ("HOME", "/home/u")],
        );
        m.probes.rejects = vec!["/bin/zed"];
        m.put("/bin/zed");
        // The daemon rejects `--version`, so a PATH `zed` alone is no editor.
        assert!(m.editors().is_empty());
        // The fallback directory's zed is probed and accepted.
        m.put("/home/u/.local/bin/zed");
        assert_eq!(m.editors(), ["zed"]);
        // A later PATH zed is tried after the rejected earlier one.
        let mut m = machine(Platform::Linux, &[("PATH", "/bin:/later")]);
        m.probes.rejects = vec!["/bin/zed"];
        m.put("/bin/zed");
        m.put("/later/zed");
        assert_eq!(m.editors(), ["zed"]);
        assert_eq!(*m.probes.asked.borrow(), ["/bin/zed", "/later/zed"]);
    }

    #[test]
    fn zeditor_is_used_without_a_probe_and_other_platforms_differ() {
        let linux = machine(Platform::Linux, &[("PATH", "/bin")]);
        linux.put("/bin/zeditor");
        assert_eq!(linux.editors(), ["zed"]);
        assert!(linux.probes.asked.borrow().is_empty());
        // Outside Linux a bare zeditor is not looked for first, but is still a Zed command.
        let mut mac = machine(Platform::Darwin, &[("PATH", "/bin")]);
        mac.put("/bin/zeditor");
        assert_eq!(mac.editors(), ["zed"]);
        // The macOS app bundle's cli needs no probe; a PATH zed does.
        let mac2 = machine(Platform::Darwin, &[("PATH", "/bin")]);
        mac2.put("/Applications/Zed.app/Contents/MacOS/cli");
        assert_eq!(mac2.editors(), ["zed"]);
        assert!(mac2.probes.asked.borrow().is_empty());
        mac.probes.rejects = vec!["/bin/zed"];
        mac.put("/bin/zed");
        assert_eq!(mac.editors(), ["zed"]);
        mac.env.insert("PATH".into(), "/elsewhere".into());
        assert!(mac.editors().is_empty());
    }

    #[test]
    fn cursor_needs_an_ide_behind_the_script_off_windows() {
        let mut m = machine(
            Platform::Linux,
            &[("PATH", "/bin:/later"), ("HOME", "/home/u")],
        );
        m.probes.rejects = vec!["/bin/cursor"];
        m.put("/bin/cursor");
        assert!(m.editors().is_empty());
        m.put("/later/cursor");
        assert_eq!(m.editors(), ["cursor"]);

        // A bundle's script is probed too, and passes here.
        let mac = machine(Platform::Darwin, &[("PATH", ""), ("HOME", "/Users/u")]);
        mac.put("/Applications/Cursor.app/Contents/Resources/app/bin/cursor");
        assert_eq!(mac.editors(), ["cursor"]);
        assert_eq!(
            *mac.probes.asked.borrow(),
            ["/Applications/Cursor.app/Contents/Resources/app/bin/cursor"]
        );
    }

    #[test]
    fn file_manager_by_platform() {
        let mac = machine(Platform::Darwin, &[("PATH", "/usr/bin")]);
        assert!(mac.editors().is_empty());
        mac.put("/usr/bin/open");
        assert_eq!(mac.editors(), ["file-manager"]);
        let config = mac.host().discover();
        assert_eq!(config["shellRevealInFileManager"], true);
        assert_eq!(config["shellRevealInFileManagerKind"], "finder");

        let env = [("PATH", "C:\\Windows"), ("SYSTEMROOT", "C:\\Windows")];
        let windows = machine(Platform::Win32, &env);
        windows.put("C:\\Windows\\explorer.exe");
        assert_eq!(windows.editors(), ["file-manager"]);
        // Explorer alone offers the editor but cannot reveal: no capability is advertised.
        assert_eq!(
            windows.host().discover(),
            json!({"availableEditors": ["file-manager"]})
        );
        windows.put("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        assert_eq!(
            windows.host().discover()["shellRevealInFileManagerKind"],
            "file-explorer"
        );
        // windir stands in for SYSTEMROOT, and C:\Windows for both.
        let mut moved = machine(
            Platform::Win32,
            &[("PATH", "D:\\Win"), ("windir", "D:\\Win")],
        );
        moved.put("D:\\Win\\explorer.exe");
        moved.put("D:\\Win\\System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        assert_eq!(
            moved.host().discover()["shellRevealInFileManagerKind"],
            "file-explorer"
        );
        moved.env.clear();
        assert!(moved.editors().is_empty());
    }

    #[test]
    fn linux_file_manager_needs_a_session_and_a_directory_handler() {
        let mut m = machine(Platform::Linux, &[("PATH", "/bin")]);
        m.put("/bin/xdg-open");
        m.put("/bin/xdg-mime");
        // No display: nobody to show a window to.
        assert!(m.editors().is_empty());
        m.env.insert("DISPLAY".into(), "  ".into());
        assert!(m.editors().is_empty());
        m.env.insert("DISPLAY".into(), ":0".into());
        let config = m.host().discover();
        assert_eq!(config["availableEditors"], json!(["file-manager"]));
        assert_eq!(config["shellRevealInFileManagerKind"], "files");
        m.env.remove("DISPLAY");
        m.env.insert("WAYLAND_DISPLAY".into(), "wayland-1".into());
        assert_eq!(m.editors(), ["file-manager"]);
        // Without a handler xdg-open launches silently fail.
        m.probes.handler = false;
        assert!(m.editors().is_empty());
        m.probes.handler = true;
        std::fs::remove_file(mapped(m.root.path(), "/bin/xdg-mime")).unwrap();
        assert!(m.editors().is_empty());
    }

    #[test]
    fn wsl_uses_explorer_or_falls_back_to_the_linux_file_manager() {
        let env = [
            ("PATH", "/mnt/c/Windows:/bin"),
            ("WSL_DISTRO_NAME", "Ubuntu"),
            ("WSL_INTEROP", "/run/WSL/1_interop"),
        ];
        let mut m = machine(Platform::Linux, &env);
        assert!(m.editors().is_empty());
        m.put("/mnt/c/Windows/explorer.exe");
        assert_eq!(m.editors(), ["file-manager"]);
        // Reveal needs PowerShell too; without it the capability is not advertised.
        assert_eq!(
            m.host().discover(),
            json!({"availableEditors": ["file-manager"]})
        );
        m.put("/mnt/c/Windows/powershell.exe");
        assert_eq!(
            m.host().discover()["shellRevealInFileManagerKind"],
            "file-explorer"
        );

        // No distro name (only the interop socket): Explorer is not used, WSLg's files is.
        m.env.remove("WSL_DISTRO_NAME");
        assert!(m.editors().is_empty());
        m.env.insert("DISPLAY".into(), ":0".into());
        assert!(m.editors().is_empty());
        m.put("/bin/xdg-open");
        m.put("/bin/xdg-mime");
        let config = m.host().discover();
        assert_eq!(config["availableEditors"], json!(["file-manager"]));
        assert_eq!(config["shellRevealInFileManagerKind"], "files");

        // Over SSH or in a container the host's desktop is not the user's: plain Linux rules.
        for guard in ["SSH_CONNECTION", "SSH_TTY", "container"] {
            let mut m = machine(Platform::Linux, &env);
            m.put("/mnt/c/Windows/explorer.exe");
            m.put("/mnt/c/Windows/powershell.exe");
            m.env.insert(guard.into(), String::new());
            assert!(m.editors().is_empty(), "{guard}");
        }
    }

    #[test]
    fn config_fields_keep_nodes_order_and_presence() {
        let m = machine(Platform::Darwin, &[("PATH", "/usr/bin")]);
        m.put("/usr/bin/open");
        m.put("/usr/bin/code");
        let config = m.host().discover();
        let keys: Vec<_> = config.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "availableEditors",
                "shellRevealInFileManager",
                "shellRevealInFileManagerKind"
            ]
        );
        assert_eq!(
            config["availableEditors"],
            json!(["vscode", "file-manager"])
        );
    }

    #[test]
    fn session_environment_keeps_the_display_variables_raw() {
        let output = json!({"type": "as", "data": [
            "DISPLAY=:0",
            "HOME=/home/user",
            "WAYLAND_DISPLAY=wayland-1",
            "XAUTHORITY=/home/user/auth files/cookie",
        ]});
        assert_eq!(
            parse_session_environment(&output.to_string()),
            Env::from([
                ("DISPLAY".to_owned(), ":0".to_owned()),
                ("WAYLAND_DISPLAY".to_owned(), "wayland-1".to_owned()),
                (
                    "XAUTHORITY".to_owned(),
                    "/home/user/auth files/cookie".to_owned()
                ),
            ])
        );
        assert!(parse_session_environment("invalid JSON").is_empty());
        assert!(parse_session_environment("{\"data\":[42]}").is_empty());
        assert!(parse_session_environment("{\"data\":[\"DISPLAY=:0\",42]}").is_empty());
    }

    #[test]
    fn probes_report_exit_output_and_timeouts() {
        let (shell, flag) = if cfg!(windows) {
            ("cmd", "/c")
        } else {
            ("sh", "-c")
        };
        let wait = if cfg!(windows) {
            "ping -n 20 127.0.0.1 > nul"
        } else {
            "sleep 20"
        };
        let limit = Duration::from_millis(300);
        assert!(
            matches!(run(shell, &[flag, "echo Zed 1"], Duration::from_secs(10)),
            Ran::Done(true, out) if out.starts_with("Zed 1"))
        );
        assert!(matches!(
            run(shell, &[flag, "exit 3"], Duration::from_secs(10)),
            Ran::Done(false, _)
        ));
        assert!(matches!(run(shell, &[flag, wait], limit), Ran::TimedOut));
        assert!(matches!(run("t3-no-such-program", &[], limit), Ran::Failed));
        // The editor probe's verdicts: a failed or slow Cursor probe differ from Zed's.
        assert!(!Spawn.runs_as_editor("t3-no-such-program", false));
    }

    #[test]
    fn the_cache_serves_stale_values_while_it_rescans() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SCANS: AtomicUsize = AtomicUsize::new(0);
        static CACHE: Cache = Cache::new(no_editors);
        fn scan() -> Value {
            thread::sleep(Duration::from_millis(50));
            json!(SCANS.fetch_add(1, Ordering::SeqCst) + 1)
        }
        let (ttl, wait) = (Duration::from_secs(3600), Duration::from_secs(10));
        assert_eq!(CACHE.get(ttl, wait, scan), 1);
        assert_eq!(CACHE.get(ttl, wait, scan), 1);
        assert_eq!(SCANS.load(Ordering::SeqCst), 1);
        // Expired: the old value comes back at once, and the rescan replaces it.
        assert_eq!(CACHE.get(Duration::ZERO, wait, scan), 1);
        let deadline = Instant::now() + Duration::from_secs(10);
        while CACHE.get(ttl, wait, scan) != 2 {
            assert!(Instant::now() < deadline, "no rescan");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_first_scan_that_outlasts_the_wait_reports_no_editors() {
        static CACHE: Cache = Cache::new(no_editors);
        fn scan() -> Value {
            thread::sleep(Duration::from_millis(300));
            json!({"availableEditors": ["zed"]})
        }
        let ttl = Duration::from_secs(3600);
        assert_eq!(
            CACHE.get(ttl, Duration::from_millis(20), scan),
            json!({"availableEditors": []})
        );
        assert_eq!(
            CACHE.get(ttl, Duration::from_secs(10), scan),
            json!({"availableEditors": ["zed"]})
        );
    }

    #[test]
    fn a_panicking_scan_reports_no_editors_and_is_retried() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CACHE: Cache = Cache::new(no_editors);
        static SCANS: AtomicUsize = AtomicUsize::new(0);
        fn scan() -> Value {
            if SCANS.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("first scan fails");
            }
            json!({"availableEditors": ["zed"]})
        }
        let wait = Duration::from_secs(10);
        let none = json!({"availableEditors": []});
        assert_eq!(CACHE.get(Duration::from_secs(3600), wait, scan), none);
        let deadline = Instant::now() + wait;
        while CACHE.get(Duration::ZERO, wait, scan) == none {
            assert!(Instant::now() < deadline, "no rescan after the panic");
            thread::sleep(Duration::from_millis(20));
        }
    }
}
