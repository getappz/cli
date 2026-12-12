//! Node's one-click provider update (`providerMaintenanceRunner`): the Claude and Codex native
//! updaters, mise, Homebrew, and global npm, Vite+, bun, pnpm, yarn and Volta installs. The
//! other installers Node knows stay manual-only here.
use super::{Key, version};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Condvar, LazyLock, Mutex, mpsc},
    thread,
    time::{Duration, SystemTime},
};

const OUTPUT_MAX_BYTES: usize = 10_000;
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_MAX_BYTES: usize = 256 * 1_024;
const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const PROGRESS_MAX_LENGTH: usize = 200;
const PARTIAL_LINE_MAX_LENGTH: usize = 4_096;
pub(super) const CLAUDE_RELEASES: &str = "https://downloads.claude.ai/claude-code-releases";
const UPDATE_ACTION_MESSAGE: &str = "Install the update now or review provider settings.";
const CHOCOLATEY_PACKAGE: &str = "claude-code";
/// The lock key of an install only its user can update: its command is advice, not an action.
const MANUAL: &str = "manual";

/// What runs an instance's update: `ProviderMaintenanceCapabilities.update`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Updater {
    pub executable: String,
    pub args: Vec<String>,
    pub lock_key: String,
    /// The instance's environment, plus what the updater itself needs.
    pub environment: Vec<(String, String)>,
    pub npm_prefix: Option<String>,
}

impl Updater {
    /// The command a user could run instead (`updateCommand`).
    pub(crate) fn command(&self) -> String {
        let executable = match self.lock_key.as_str() {
            // Node names these installers rather than the path it found.
            "mise" => "mise".to_owned(),
            "homebrew" => "brew".to_owned(),
            _ => {
                let executable = quote_word(&self.executable);
                // Windows terminals default to PowerShell, where a quoted executable needs `&`.
                if cfg!(windows) && executable != self.executable { format!("& {executable}") } else { executable }
            }
        };
        std::iter::once(executable)
            .chain(self.args.iter().map(|arg| quote_word(arg)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Whether this server runs the update (`capabilities.update !== null`); otherwise the
    /// command is Node's `manualCommand`.
    pub(crate) fn runs(&self) -> bool {
        self.lock_key != MANUAL
    }

    /// `installationTargetKey`: two requests for one key are one update.
    fn target_key(&self, driver: &str) -> String {
        ["installation", driver, &self.lock_key, &self.executable]
            .into_iter()
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("\0")
    }
}

fn quote_word(word: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_./:@=-".contains(c) || (cfg!(windows) && c == '\\');
    if !word.is_empty() && word.chars().all(safe) {
        word.to_owned()
    } else if cfg!(windows) {
        format!("'{}'", word.replace(['\'', '\u{2018}', '\u{2019}'], "''"))
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

pub(super) fn normalize(path: &str) -> String {
    path.replace('\\', "/").to_lowercase()
}

fn codex_standalone_home(path: &str) -> Option<String> {
    let slashed = path.replace('\\', "/");
    let index = slashed.to_lowercase().rfind("/packages/standalone/")?;
    let home = &slashed[..index];
    let root = home.is_empty() || (home.len() == 2 && home.ends_with(':'));
    Some(path[..index + usize::from(root)].to_owned())
}

fn native_path(driver: &str, path: &str) -> bool {
    match driver {
        "claudeAgent" => {
            let normalized = normalize(path);
            normalized.ends_with("/.local/bin/claude.exe")
                || normalized.contains("/.local/share/claude/")
                || normalized.contains("/claude/versions/")
        }
        "codex" => codex_standalone_home(path).is_some(),
        _ => false,
    }
}

/// `npmGlobalPrefixFromCommandPath`.
pub(super) fn npm_prefix_from_path(real: &str, package: &str) -> Option<String> {
    let slashed = real.replace('\\', "/");
    let normalized = slashed.to_lowercase();
    let index = normalized.rfind(&format!("/lib/node_modules/{}/", package.to_lowercase()))?;
    let before = &normalized[..index];
    if before.contains("/node_modules/") {
        return None;
    }
    // mise tool layouts resemble npm globals; only globals under its Node install belong to npm.
    if let Some(tool) = before.rfind("/mise/installs/").map(|at| &before[at + 15..])
        && tool.split('/').count() == 2
        && !tool.starts_with("node/")
    {
        return None;
    }
    Some(if index == 0 { "/".into() } else { slashed[..index].to_owned() })
}

/// `resolveNpmGlobalPrefix`: on Windows npm's shims sit beside `node_modules`.
fn npm_prefix(resolved: &Path, real: &Path, package: &str) -> Option<String> {
    let real_text = real.display().to_string();
    if let Some(prefix) = npm_prefix_from_path(&real_text, package) {
        return Some(prefix);
    }
    if !cfg!(windows) {
        return None;
    }
    let manifest = |prefix: &Path| package.split('/').fold(prefix.join("node_modules"), |path, part| path.join(part)).join("package.json").is_file();
    let shims = resolved.parent()?;
    if manifest(shims) {
        return Some(shims.display().to_string());
    }
    let index = normalize(&real_text).find(&format!("/node_modules/{}/", package.to_lowercase())).filter(|index| *index > 0)?;
    let prefix = Path::new(&real_text[..index]);
    let name = real.file_stem()?.to_string_lossy();
    (prefix.join(format!("{name}.cmd")).is_file() && manifest(prefix)).then(|| prefix.display().to_string())
}

/// Installs another installer owns, which Node leaves manual-only or updates with that installer.
fn owned_elsewhere(driver: &str, path: &str, environment: &[(String, String)]) -> bool {
    let normalized = normalize(path);
    let mise = mise_path(&normalized, environment);
    let winget = driver == "claudeAgent"
        && regex::Regex::new(r"^[a-z]:/(?:users/[^/]+/appdata/local/microsoft|program files(?: \(x86\))?)/winget/(?:links|packages/anthropic\.claudecode_[^/]+)/claude\.exe$")
            .is_ok_and(|pattern| pattern.is_match(&normalized));
    mise || winget
        || chocolatey_path(driver, path, environment)
        || normalized.starts_with("/nix/store/")
        || normalized.contains("/.bun/install/")
        || (normalized.contains("/pnpm/") && !pnpm_global(&normalized))
        || normalized.contains("/volta/tools/")
        || normalized.contains("/.volta/")
}

/// `isChocolateyClaudeCommandPath`: Chocolatey's shim is not a symlink, so realpath cannot prove
/// its owner.
fn chocolatey_path(driver: &str, path: &str, environment: &[(String, String)]) -> bool {
    let normalized = normalize(path);
    driver == "claudeAgent"
        && (regex::Regex::new(r"/chocolatey/(?:bin|lib/claude-code/tools)/claude\.exe$").is_ok_and(|pattern| pattern.is_match(&normalized))
            || super::environment_value(environment, "ChocolateyInstall").filter(|root| !root.trim().is_empty()).is_some_and(|root| {
                let root = normalize(root.trim_end_matches(['/', '\\']));
                normalized == format!("{root}/bin/claude.exe") || normalized == format!("{root}/lib/claude-code/tools/claude.exe")
            }))
}

/// `parseChocolateyLatestVersion`: `choco search --exact --limit-output` prints `<id>|<version>`.
pub(super) fn chocolatey_latest(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let mut cells = line.trim().split('|');
        let (id, version) = (cells.next().unwrap_or_default(), cells.next().unwrap_or_default());
        id.eq_ignore_ascii_case(CHOCOLATEY_PACKAGE).then(|| version.trim().to_owned())
    }).filter(|version| !version.is_empty())
}

/// `isMiseCommandPath`, on a normalized path: npm globals under mise's own Node belong to npm.
fn mise_path(normalized: &str, environment: &[(String, String)]) -> bool {
    let dir = |name: &str, segments: &[&str]| {
        super::environment_value(environment, name).filter(|value| !value.trim().is_empty()).map(|root| {
            std::iter::once(normalize(&root).trim_end_matches('/').to_owned())
                .chain(segments.iter().map(|segment| (*segment).to_owned()))
                .collect::<Vec<_>>()
                .join("/")
        })
    };
    let under = |root: &Option<String>| root.as_ref().is_some_and(|root| normalized.starts_with(&format!("{root}/")));
    let install_roots = [
        dir("MISE_DATA_DIR", &["installs"]), dir("MISE_DATA_DIR", &["i"]), dir("MISE_SYSTEM_DATA_DIR", &["installs"]),
        dir("MISE_INSTALLS_DIR", &[]), dir("MISE_INSTALL_STORE_DIR", &[]), dir("MISE_SYSTEM_INSTALLS_DIR", &[]),
    ];
    let other_roots = [dir("MISE_DATA_DIR", &["shims"]), dir("MISE_DATA_DIR", &["command-wrappers"]), dir("MISE_SYSTEM_DATA_DIR", &["shims"])];
    (normalized.contains("/mise/installs/") && !normalized.contains("/mise/installs/node/"))
        || normalized.contains("/mise/shims/")
        || normalized.contains("/mise/command-wrappers/")
        || install_roots.iter().any(|root| under(root) && !under(&root.as_ref().map(|root| format!("{root}/node"))))
        || other_roots.iter().any(under)
}

/// `isMiseWrapperScript`: a small script that runs the tool through `mise x`.
fn mise_wrapper(real: &Path) -> bool {
    let mut script = String::new();
    let small = fs::metadata(real).is_ok_and(|meta| meta.len() <= 16 * 1_024);
    small
        && fs::File::open(real).and_then(|file| file.take(16 * 1_024).read_to_string(&mut script)).is_ok()
        && script.starts_with("#!")
        && regex::Regex::new(r"\bmise\s+(?:x|exec)\b").is_ok_and(|pattern| pattern.is_match(&script))
}

/// The mise registry tool that installs each driver.
fn mise_tool(driver: &str) -> Option<&'static str> {
    match driver {
        "claudeAgent" => Some("claude"),
        "codex" => Some("codex"),
        _ => None,
    }
}

/// `mise ls --json --installed <tool>`'s installs, refusing any other tool's.
fn mise_installs(listing: &str, tool: &str) -> Vec<Value> {
    match serde_json::from_str(listing) {
        Ok(Value::Array(installs)) => installs,
        Ok(Value::Object(by_tool)) if by_tool.keys().all(|name| name == tool) => {
            by_tool.get(tool).and_then(Value::as_array).cloned().unwrap_or_default()
        }
        _ => Vec::new(),
    }
}

/// `resolveMiseProviderMaintenance`: `None` when the executable does not look like mise's, else
/// what mise can update. Upgrades need an active `latest` install of the driver's tool, launched
/// through a shim or the `latest` link `mise upgrade` moves; a fixed version stays manual-only.
/// Unlike Node, paths that do not look like mise's are not asked about.
fn mise(driver: &str, resolved: &Path, real: &Path, environment: &[(String, String)]) -> Option<Option<Updater>> {
    let real_text = real.display().to_string();
    let shim = regex::Regex::new(r"(?:^|/)mise(?:\.exe)?$").is_ok_and(|pattern| pattern.is_match(&normalize(&real_text)));
    let looks = shim
        || [resolved, real].iter().any(|path| mise_path(&normalize(&path.display().to_string()), environment))
        || mise_wrapper(real);
    looks.then(|| mise_updater(driver, shim, resolved, real, environment))
}

fn mise_updater(driver: &str, shim: bool, resolved: &Path, real: &Path, environment: &[(String, String)]) -> Option<Updater> {
    let tool = mise_tool(driver)?;
    let resolved_text = normalize(&resolved.display().to_string());
    let command_name = resolved_text.rsplit('/').next().unwrap_or_default();
    let command_name = regex::Regex::new(r"\.(?:exe|cmd|bat|ps1)$").map_or(command_name.to_owned(), |pattern| pattern.replace(command_name, "").into_owned());
    // A shim runs whatever mise resolves for its own name, which must be the driver's tool.
    if shim && command_name != tool {
        return None;
    }
    let canonical = |path: &str| fs::canonicalize(path).map(|path| super::dunce_path(&path)).unwrap_or_else(|_| path.to_owned());
    let mise = version::tool(environment, "mise").or_else(|| shim.then(|| real.to_owned()))?;
    let ask = |args: &[&str]| probe_with(&mise, environment, args, &[0], &[], PROBE_TIMEOUT);
    let which = ask(&["which", tool]).map(|text| text.trim().to_owned()).filter(|text| !text.is_empty()).map(|text| canonical(&text));
    // Through a shim the server runs whatever mise resolves; otherwise the configured binary.
    let binary = if shim { which.clone()? } else { real.display().to_string() };
    let binary = normalize(&binary);
    if which.as_deref().map(normalize).as_ref() != Some(&binary) {
        return None;
    }
    let under = |path: &str, dir: &str| path.starts_with(&format!("{}/", normalize(dir).trim_end_matches('/')));
    let install = mise_installs(&ask(&["ls", "--json", "--installed", tool])?, tool).into_iter().find(|install| {
        install["install_path"].as_str().is_some_and(|path| under(&binary, &canonical(path)))
            && install["active"] == true
            && install["requested_version"] == "latest"
    })?;
    if !shim {
        let path = install["install_path"].as_str()?.replace('\\', "/");
        let tool_dir = path.trim_end_matches('/').rsplit_once('/')?.0.to_owned();
        if ![canonical(&tool_dir), tool_dir].iter().any(|dir| under(&resolved_text, &format!("{dir}/latest"))) {
            return None;
        }
    }
    // `mise upgrade <short name>` skips a tool configured by its backend name, like `npm:<pkg>`.
    let configured = ask(&["ls", "--json", "--installed"]).and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let name = configured
        .as_ref()
        .and_then(Value::as_object)
        .and_then(|tools| {
            tools.iter().find(|(_, installs)| {
                installs.as_array().is_some_and(|installs| installs.iter().any(|candidate| candidate["install_path"] == install["install_path"]))
            })
        })
        .map_or_else(|| tool.to_owned(), |(name, _)| name.clone());
    Some(Updater {
        executable: mise.display().to_string(),
        args: vec!["upgrade".into(), name],
        lock_key: "mise".into(),
        // mise read its config from this environment, so the upgrade runs in it too.
        environment: environment.to_vec(),
        npm_prefix: None,
    })
}

/// `mise latest <tool>`: settings such as `minimum_release_age` hold mise behind the registry.
fn mise_latest(updater: &Updater, tool: &str) -> Option<String> {
    let latest = probe_with(Path::new(&updater.executable), &updater.environment, &["latest", tool], &[0], &[], PROBE_TIMEOUT)?;
    let latest = latest.trim();
    (!latest.is_empty() && !latest.contains(char::is_whitespace)).then(|| latest.to_owned())
}

/// `isVitePlusGlobalCommandPath`: shims in `<VP_HOME>/bin`, which is `~/.vite-plus`,
/// `~/.local/share/vite-plus` with the XDG layout, or `%LOCALAPPDATA%\vite-plus`.
fn vite_plus_path(path: &Path) -> bool {
    regex::Regex::new(r"/(?:\.vite-plus|\.local/share/vite-plus|appdata/local/vite-plus)/bin/")
        .is_ok_and(|pattern| pattern.is_match(&normalize(&path.display().to_string())))
}

/// `followVitePlusSystemFirstShim`: with `shimMode: "system_first"` (`vp env off`), a Vite+ shim
/// runs the next same-named command on PATH, so that command is the install.
fn follow_vite_plus(resolved: &Path, environment: &[(String, String)]) -> Option<(PathBuf, PathBuf)> {
    if !vite_plus_path(resolved) {
        return None;
    }
    let shims = resolved.parent()?;
    let data = shims.parent()?;
    let value = |name: &str| super::environment_value(environment, name).filter(|value| !value.is_empty());
    // Without VP_HOME, the XDG layout keeps config in `$XDG_CONFIG_HOME/vite-plus`.
    let home = value("VP_HOME").is_none().then(|| {
        regex::Regex::new(r"^(.*)/\.local/share/vite-plus$").ok()?.captures(&data.display().to_string().replace('\\', "/")).map(|home| home[1].to_owned())
    }).flatten();
    let xdg = home.map(|home| value("XDG_CONFIG_HOME").map_or_else(|| Path::new(&home).join(".config"), PathBuf::from).join("vite-plus"));
    let config = xdg.into_iter().chain([data.to_owned()]).find_map(|dir| fs::read_to_string(dir.join("config.json")).ok())?;
    if serde_json::from_str::<Value>(&config).ok()?["shimMode"] != "system_first" {
        return None;
    }
    let key = |dir: &Path| normalize(&dir.display().to_string()).trim_end_matches('/').to_owned();
    let path = crate::provider_run::instance_path(environment).map(Into::into).or_else(|| env::var_os("PATH"))?;
    let path = env::join_paths(env::split_paths(&path).filter(|dir| key(dir) != key(shims))).ok()?;
    let mut lookup = environment.to_vec();
    lookup.push(("PATH".into(), path.to_string_lossy().into_owned()));
    let name = resolved.file_name()?.to_string_lossy();
    let name = regex::Regex::new(r"(?i)\.(?:exe|cmd|bat|ps1)$").ok()?.replace(&name, "").into_owned();
    let next = version::tool(&lookup, &name)?;
    let next_real = fs::canonicalize(&next).map(|path| PathBuf::from(super::dunce_path(&path))).unwrap_or_else(|_| next.clone());
    Some((next, next_real))
}

/// `resolveVitePlusInstallableLatestVersion`: `vp i -g` installs through the npm beside Vite+'s
/// managed Node, which `vp env current` names unless it reports a system one. `npm pack` honours
/// npm's release-age settings, which `npm view` ignores, and resolves `@latest` as install does.
fn vite_plus_latest(package: &str, environment: &[(String, String)]) -> Option<String> {
    let current: Value = serde_json::from_str(&probe(environment, "vp", &["env", "current", "--json"], &[0], &[])?).ok()?;
    let node = &current["node"];
    let bin = Path::new(node["bin_path"].as_str()?);
    if node["installed"] != true || node["source"] == "system PATH" || !node["source"].is_string() || !bin.is_absolute() {
        return None;
    }
    let npm = bin.parent()?.join(if cfg!(windows) { "npm.cmd" } else { "npm" });
    let packed = probe_with(&npm, environment, &["pack", "--dry-run", "--json=false", "--global", &format!("{package}@latest")], &[0], &[], PROBE_TIMEOUT)?;
    npm_pack_version(&packed, package)
}

/// npm names the tarball `<name>-<version>.tgz`, dropping a scope's `@` and its `/`.
pub(super) fn npm_pack_version(stdout: &str, package: &str) -> Option<String> {
    let prefix = format!("{}-", package.strip_prefix('@').unwrap_or(package).replacen('/', "-", 1));
    let version = stdout.trim().strip_prefix(&prefix)?.strip_suffix(".tgz")?;
    (!version.is_empty() && !version.contains(char::is_whitespace)).then(|| version.to_owned())
}

/// `isPnpmGlobalCommandPath`, on a normalized path.
fn pnpm_global(normalized: &str) -> bool {
    ["/.local/share/pnpm/", "/library/pnpm/", "/local/share/pnpm/", "/appdata/local/pnpm/", "/pnpm/global/"]
        .iter()
        .any(|segment| normalized.contains(segment))
}

/// `isVoltaPackageInstall`: Volta's bin entries only identify its shim; the package image proves
/// ownership. POSIX links point at `volta-shim`; Windows Volta 2 writes `volta run` scripts.
fn volta_install(resolved: &Path, real: &Path, package: &str) -> bool {
    let Some(home) = resolved.parent().and_then(Path::parent) else { return false };
    let image = package.split('/').fold(home.join("tools").join("image").join("packages"), |path, part| path.join(part));
    if !image.exists() {
        return false;
    }
    let name = real.file_name().map(|name| name.to_string_lossy().to_lowercase()).unwrap_or_default();
    if name == "volta-shim" || name == "volta-shim.exe" {
        return true;
    }
    let mut script = String::new();
    let read = fs::File::open(real).and_then(|file| file.take(16 * 1_024).read_to_string(&mut script));
    let script = script.replace("\r\n", "\n");
    read.is_ok() && matches!(script.strip_suffix('\n').unwrap_or(&script), "@echo off\nvolta run %~n0 %*" | "#!/bin/bash\nvolta run \"$(basename $0)\" \"$@\"")
}

/// `resolvePackageManagedProviderMaintenance` for the updaters this server runs: `None` is a
/// manual-only install. `resolved` is the executable found on PATH, `real` its target.
pub(crate) fn resolve(driver: &str, resolved: &Path, real: &Path, environment: &[(String, String)]) -> Option<Updater> {
    let package = version::package(driver)?;
    let followed = follow_vite_plus(resolved, environment);
    let (resolved, real) = followed.as_ref().map_or((resolved, real), |(resolved, real)| (resolved.as_path(), real.as_path()));
    let paths = [resolved.display().to_string(), real.display().to_string()];
    // Chocolatey's package directory is writable only by administrators, and `claude update`
    // through its shim installs a native copy elsewhere, so the user runs the upgrade.
    if cfg!(windows) && paths.iter().any(|path| chocolatey_path(driver, path, environment)) {
        return Some(Updater {
            executable: "choco".into(),
            args: vec!["upgrade".into(), CHOCOLATEY_PACKAGE.into()],
            lock_key: MANUAL.into(),
            environment: environment.to_vec(),
            npm_prefix: None,
        });
    }
    if let Some(mise) = mise(driver, resolved, real, environment) {
        return mise;
    }
    // After mise: a shim of a Nix-installed mise resolves into the store, yet its installs are writable.
    if !paths.iter().any(|path| normalize(path).starts_with("/nix/store/"))
        && let Some(port) = macports_owner(&paths, environment)
    {
        return port.map(|name| Updater {
            executable: "sudo".into(),
            args: vec!["port".into(), "upgrade".into(), name],
            lock_key: MANUAL.into(),
            environment: environment.to_vec(),
            npm_prefix: None,
        });
    }
    let volta = volta_install(resolved, real, package);
    if paths.iter().any(|path| owned_elsewhere(driver, path, environment)) && !volta {
        return None;
    }
    if paths.iter().any(|path| native_path(driver, path)) && npm_prefix_from_path(&paths[1], package).is_none() {
        let mut environment = environment.to_vec();
        if driver == "codex" {
            // Standalone updates find their install through CODEX_HOME.
            let home = paths.iter().rev().find_map(|path| codex_standalone_home(path))?;
            environment.push(("CODEX_HOME".into(), home));
        }
        return Some(Updater {
            executable: paths[0].clone(),
            args: vec!["update".into()],
            lock_key: format!("{driver}-native"),
            environment,
            npm_prefix: None,
        });
    }
    let global = |executable: &str, args: Vec<String>| Updater {
        executable: executable.into(),
        args,
        lock_key: format!("{executable}-global"),
        environment: environment.to_vec(),
        npm_prefix: None,
    };
    if [resolved, real].into_iter().any(vite_plus_path) {
        return Some(Updater { lock_key: "vite-plus-global".into(), ..global("vp", vec!["i".into(), "-g".into(), package.into()]) });
    }
    if paths.iter().any(|path| normalize(path).contains("/.bun/bin/")) {
        return Some(global("bun", vec!["i".into(), "-g".into(), format!("{package}@latest")]));
    }
    if paths.iter().any(|path| pnpm_global(&normalize(path))) {
        // pnpm 10 skips unapproved scripts; the approval flag requires 10.4+.
        let allow_build = probe(environment, "pnpm", &["--version"], &[0], &[]).is_some_and(|version| super::semver::satisfies_range(version.trim(), ">=10.4.0"));
        let mut args = vec!["add".into(), "-g".into()];
        args.extend(allow_build.then(|| format!("--allow-build={package}")));
        args.push(format!("{package}@latest"));
        return Some(global("pnpm", args));
    }
    if paths.iter().any(|path| regex::Regex::new(r"/yarn/(?:data/)?global/node_modules/").is_ok_and(|pattern| pattern.is_match(&normalize(path)))) {
        return Some(global("yarn", vec!["global".into(), "add".into(), format!("{package}@latest")]));
    }
    if volta {
        return Some(Updater { lock_key: "volta".into(), ..global("volta", vec!["install".into(), format!("{package}@latest")]) });
    }
    // npm proof outranks a containing Homebrew keg; Homebrew Node globals still belong to npm.
    // Both drivers' updaters only find installs on their own paths, so the rest stay manual.
    let Some(prefix) = npm_prefix(resolved, real, package) else { return homebrew(real, environment) };
    Some(Updater {
        executable: "npm".into(),
        args: vec![
            "install".into(), "-g".into(), "--prefix".into(), prefix.clone(),
            format!("--allow-scripts={package}"), format!("{package}@latest"),
        ],
        lock_key: format!("npm-global:{}", normalize(&prefix)),
        environment: environment.to_vec(),
        npm_prefix: Some(prefix),
    })
}

/// `resolveMacPortsOwner`: a MacPorts prefix holds `bin/port`, so the port of every ancestor is
/// asked which port provides the command paths under it. `Some(None)`: owned by an unnamed port.
fn macports_owner(paths: &[String], environment: &[(String, String)]) -> Option<Option<String>> {
    if cfg!(windows) {
        return None;
    }
    let mut paths = paths.to_vec();
    paths.dedup();
    let mut ports: Vec<PathBuf> = Vec::new();
    for dir in paths.iter().flat_map(|path| Path::new(path).ancestors().skip(1)) {
        let port = dir.join("bin").join("port");
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    let provided = regex::Regex::new(r"\bis provided by: (\S+)").ok()?;
    for port in ports.iter().filter(|port| port.is_file()) {
        let Some(prefix) = port.parent().and_then(Path::parent) else { continue };
        let prefix = format!("{}/", normalize(&prefix.display().to_string()).trim_end_matches('/'));
        let owned: Vec<&str> = paths.iter().filter(|path| normalize(path).starts_with(&prefix)).map(String::as_str).collect();
        if owned.is_empty() {
            continue;
        }
        let args: Vec<&str> = std::iter::once("provides").chain(owned).collect();
        // A failed registry lookup is no proof that the files are free to update.
        let Some(output) = probe_with(port, environment, &args, &[0], &[], PROBE_TIMEOUT) else { return Some(None) };
        if let Some(name) = provided.captures(&output) {
            let name = &name[1];
            let valid = name.chars().all(|c| c.is_ascii_alphanumeric() || "_.+-".contains(c));
            return Some(valid.then(|| name.to_owned()));
        }
    }
    None
}

/// `homebrewOwnershipFromCommandPath`: the keg's prefix, name and whether it is a cask.
fn homebrew_keg(real: &Path) -> Option<(String, String, bool)> {
    let slashed = real.display().to_string().replace('\\', "/");
    let keg = regex::Regex::new(r"(?i)^(.*)/(cellar|caskroom)/([^/]+)/[^/]+/").ok()?.captures(&slashed)?;
    Some((keg[1].to_owned(), keg[3].to_owned(), keg[2].eq_ignore_ascii_case("caskroom")))
}

/// `resolveHomebrewProviderMaintenance`: `brew upgrade` once a `brew` reports the keg's prefix
/// as its own. GUI servers may lack Homebrew on PATH, so the keg's own brew comes first.
fn homebrew(real: &Path, environment: &[(String, String)]) -> Option<Updater> {
    let (prefix, name, cask) = homebrew_keg(real)?;
    let keg_brew = Path::new(&prefix).join("bin").join("brew");
    let brew = if keg_brew.is_file() { keg_brew } else { version::tool(environment, "brew")? };
    let reported = probe_with(&brew, environment, &["--prefix"], &[0], &[], PROBE_TIMEOUT)?;
    let reported = reported.trim();
    let reported = fs::canonicalize(reported).map(|path| super::dunce_path(&path)).unwrap_or_else(|_| reported.to_owned());
    if reported.is_empty() || normalize(&reported) != normalize(&prefix) {
        return None;
    }
    let mut args = vec!["upgrade".to_owned()];
    args.extend(cask.then(|| "--cask".to_owned()));
    args.push(name);
    Some(Updater { executable: brew.display().to_string(), args, lock_key: "homebrew".into(), environment: environment.to_vec(), npm_prefix: None })
}

/// `parseHomebrewLatestVersion` over `brew info --json=v2 <name>`.
pub(super) fn homebrew_latest(info: &str, cask: bool) -> Option<String> {
    let info: Value = serde_json::from_str(info).ok()?;
    let version = if cask {
        info["casks"][0]["version"].as_str()?.split(',').next()?
    } else {
        info["formulae"][0]["versions"]["stable"].as_str()?
    };
    let version = version.trim();
    (!version.is_empty() && version != "latest").then(|| version.to_owned())
}

/// The updater of an instance as the turn launcher would find its executable.
pub(crate) fn resolve_instance(instance: &crate::provider_jobs::Instance, environment: &[(String, String)]) -> Option<Updater> {
    if crate::codex_managed::managed(&instance.settings) {
        return None;
    }
    let resolved = crate::provider_run::binary_on_instance_path(instance.provider, PathBuf::from(&instance.binary), environment)
        .and_then(|binary| crate::provider_run::binary(&binary))
        .ok()?;
    let real = fs::canonicalize(&resolved).map(|path| PathBuf::from(super::dunce_path(&path))).unwrap_or_else(|_| resolved.clone());
    resolve(instance.provider.driver(), &resolved, &real, environment)
}

/// The release an update would install, from the installer's own source when it has one.
pub(crate) fn latest(dir: &Path, driver: &str, updater: Option<&Updater>, environment: &[(String, String)], fresh: bool) -> Option<String> {
    let package = version::package(driver)?;
    // Manual-only installs without an installer lookup keep the default npm lookup.
    let Some(updater) = updater.filter(|updater| updater.runs() || updater.executable == "choco") else {
        // `withConfiguredNpmVersionLookup` finds and runs npm with the server's environment.
        let host: Vec<(String, String)> = env::vars().collect();
        return version::latest(dir, package, &host, version::REGISTRY);
    };
    let cache = |key: String, lookup: Box<dyn FnOnce() -> Option<String> + '_>| {
        if fresh {
            version::invalidate(&key);
            return version::cached_fresh(&key, lookup);
        }
        version::cached(&key, lookup)
    };
    // Installers whose own answer is the only one (Node's `latestVersion: null`): their settings
    // can hold them behind the registry.
    let only: Option<Box<dyn FnOnce() -> Option<String> + '_>> = match (updater.lock_key.as_str(), mise_tool(driver)) {
        ("mise", Some(tool)) => Some(Box::new(move || mise_latest(updater, tool))),
        (MANUAL, _) if updater.executable == "choco" => Some(Box::new(move || {
            chocolatey_latest(&probe(environment, "choco", &["search", CHOCOLATEY_PACKAGE, "--exact", "--limit-output"], &[0], &[])?)
        })),
        // Brew's release can lag npm's.
        ("homebrew", _) => Some(Box::new(move || {
            let name = updater.args.last()?;
            let info = probe_with(Path::new(&updater.executable), &updater.environment, &["info", "--json=v2", name], &[0], &[], PROBE_TIMEOUT)?;
            homebrew_latest(&info, updater.args.iter().any(|arg| arg == "--cask"))
        })),
        _ => None,
    };
    let installer: Option<Box<dyn FnOnce() -> Option<String> + '_>> = match updater.lock_key.as_str() {
        "bun-global" => Some(Box::new(move || bun_global_latest(package, environment))),
        "pnpm-global" => Some(Box::new(move || pnpm_global_latest(package, environment))),
        "vite-plus-global" => Some(Box::new(move || vite_plus_latest(package, environment))),
        _ => None,
    };
    // `installerLatestVersionKey`; a missing answer from the others falls through to the registry.
    let key = [updater.lock_key.as_str(), &updater.executable].into_iter().chain(updater.args.iter().map(String::as_str)).collect::<Vec<_>>().join("\0");
    if let Some(only) = only {
        return cache(key, only);
    }
    if let Some(installer) = installer
        && let Some(found) = cache(key, installer)
    {
        return Some(found);
    }
    let (key, lookup): (String, Box<dyn FnOnce() -> Option<String> + '_>) = match (&updater.npm_prefix, driver) {
        (Some(prefix), _) => (
            format!("npm-global\0{}\0{package}", normalize(prefix)),
            Box::new(|| npm_global_latest(prefix, package, environment)),
        ),
        (None, "claudeAgent") => {
            let url = format!("{}/{}", releases_base(), claude_channel(environment));
            (url.clone(), Box::new(move || claude_native_latest(&url)))
        }
        _ => (
            format!("{}\0{package}", version::REGISTRY),
            Box::new(|| version::registry_latest(version::REGISTRY, package)),
        ),
    };
    cache(key, lookup)
}

fn releases_base() -> String {
    #[cfg(test)]
    if let Some(base) = TEST_RELEASES.lock().unwrap().clone() {
        return base;
    }
    CLAUDE_RELEASES.into()
}

#[cfg(test)]
static TEST_RELEASES: Mutex<Option<String>> = Mutex::new(None);

/// `readUpdateChannel`: the last channel the user's and the managed settings name.
fn claude_channel(environment: &[(String, String)]) -> &'static str {
    let config = super::environment_value(environment, "CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|home| home.join(".claude")));
    let managed = if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode")
    } else if cfg!(windows) {
        PathBuf::from(env::var("PROGRAMFILES").unwrap_or_else(|_| r"C:\Program Files".into())).join("ClaudeCode")
    } else {
        PathBuf::from("/etc/claude-code")
    };
    let mut drop_ins: Vec<_> = fs::read_dir(managed.join("managed-settings.d"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".json") && !name.starts_with('.'))
        .collect();
    drop_ins.sort();
    let paths = config.map(|config| config.join("settings.json")).into_iter()
        .chain([managed.join("managed-settings.json")])
        .chain(drop_ins.into_iter().map(|name| managed.join("managed-settings.d").join(name)));
    paths
        .filter_map(|path| {
            let settings: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
            match settings["autoUpdatesChannel"].as_str()? {
                "stable" => Some("stable"),
                "latest" => Some("latest"),
                _ => None,
            }
        })
        .next_back()
        .unwrap_or("latest")
}

fn claude_native_latest(url: &str) -> Option<String> {
    let text = ureq::AgentBuilder::new().timeout(Duration::from_secs(4)).build().get(url).call().ok()?.into_string().ok()?;
    let text = text.trim();
    let plain = text.split('.').count() == 3 && text.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    plain.then(|| text.to_owned())
}

/// `runNpmGlobalLatestVersions`: `npm outdated` applies npm's release-age settings, and an
/// empty answer means the installed version is the eligible release.
fn npm_global_latest(prefix: &str, package: &str, environment: &[(String, String)]) -> Option<String> {
    let npm = version::npm(environment)?;
    let run = |args: &[&str]| -> Option<Value> {
        let mut command = Command::new(&npm);
        crate::provider_run::apply_environment(&mut command, environment);
        let output = command.args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        // Both exit 1 with a usable answer: updates are available, or other globals have problems.
        matches!(output.status.code(), Some(0 | 1)).then_some(())?;
        serde_json::from_slice(&output.stdout).ok()
    };
    let outdated = run(&["outdated", "-g", "--prefix", prefix, "--json", package])?;
    if outdated.get("error").is_some() {
        return None;
    }
    if let Some(latest) = outdated[package]["latest"].as_str().map(str::trim).filter(|v| !v.is_empty()) {
        return Some(latest.to_owned());
    }
    let listed = run(&["ls", "-g", "--prefix", prefix, "--depth", "0", "--json", package])?;
    listed["dependencies"][package]["version"].as_str().map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned)
}

/// `runProbe`: the stdout of a package manager on the instance's PATH when it exits with one of
/// the `ok` codes within `PROBE_TIMEOUT`; a hung or oversized probe is no answer.
fn probe(environment: &[(String, String)], name: &str, args: &[&str], ok: &[i32], extra: &[(&str, &str)]) -> Option<String> {
    probe_with(&version::tool(environment, name)?, environment, args, ok, extra, PROBE_TIMEOUT)
}

fn probe_with(executable: &Path, environment: &[(String, String)], args: &[&str], ok: &[i32], extra: &[(&str, &str)], timeout: Duration) -> Option<String> {
    let mut command = Command::new(executable);
    crate::provider_run::apply_environment(&mut command, environment);
    let mut child = command.args(args).envs(extra.iter().copied()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (sent, read) = mpsc::channel();
    thread::spawn(move || {
        let mut kept = Vec::new();
        let complete = (&mut stdout).take(PROBE_MAX_BYTES as u64 + 1).read_to_end(&mut kept).is_ok() && kept.len() <= PROBE_MAX_BYTES;
        let _ = sent.send(complete.then_some(kept));
    });
    let Some(stdout) = read.recv_timeout(timeout).ok().flatten() else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    let code = child.wait().ok()?.code()?;
    ok.contains(&code).then(|| String::from_utf8_lossy(&stdout).into_owned())
}

fn trimmed(value: &Value) -> Option<String> {
    value.as_str().map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned)
}

/// `resolvePnpmGlobalLatestVersion`: pnpm outdated respects `minimumReleaseAge`, unlike the
/// registry's latest tag, and an empty answer means the installed version is the eligible one.
fn pnpm_global_latest(package: &str, environment: &[(String, String)]) -> Option<String> {
    // pnpm outdated exits 1 when updates are available.
    let outdated = probe(environment, "pnpm", &["outdated", "-g", "--reporter=silent", "--format", "json", package], &[0, 1], &[])?;
    let outdated: Value = serde_json::from_str(&outdated).ok()?;
    if !outdated.is_object() {
        return None;
    }
    if let Some(latest) = trimmed(&outdated[package]["latest"]) {
        return Some(latest);
    }
    let listed = probe(environment, "pnpm", &["ls", "-g", "--reporter=silent", "--depth", "0", "--json", package], &[0], &[])?;
    trimmed(&serde_json::from_str::<Value>(&listed).ok()?[0]["dependencies"][package]["version"])
}

/// `parseBunOutdatedLatestVersion`: `bun outdated` has no JSON; its `Latest` column is what
/// `@latest` installs under `minimumReleaseAge`, marked `*`.
pub(super) fn bun_outdated_latest(output: &str, package: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        (cells.len() == 6 && cells[1] == package).then(|| cells[4].trim_end_matches(" *").trim().to_owned()).filter(|version| !version.is_empty())
    })
}

/// `resolveBunGlobalLatestVersion`; a missing row reads the same whether bun is current or its
/// registry failed, so the registry decides.
fn bun_global_latest(package: &str, environment: &[(String, String)]) -> Option<String> {
    // Colour draws the table with box characters and splits versions with ANSI codes.
    let outdated = probe(environment, "bun", &["outdated", "-g", package], &[0], &[("FORCE_COLOR", "0")])?;
    bun_outdated_latest(&outdated, package)
}

/// `resolveLatestProviderUpdateAction`: pnpm 11 resolves `@latest` to the newest release older
/// than `minimumReleaseAge`, so a pnpm update names the release it advertised.
pub(super) fn pinned(updater: &Updater, latest: Option<&str>) -> Updater {
    latest
        .filter(|_| updater.lock_key == "pnpm-global")
        .and_then(|version| targeted(updater, version))
        .unwrap_or_else(|| updater.clone())
}

/// `makeTargetedProviderUpdateAction`: the package-manager installs that can name an exact
/// release install `version` instead of `@latest`.
pub(super) fn targeted(updater: &Updater, version: &str) -> Option<Updater> {
    let exact = regex::Regex::new(r"^\d+\.\d+\.\d+$").is_ok_and(|pattern| pattern.is_match(version));
    let vite = updater.lock_key == "vite-plus-global";
    let installer = vite || updater.lock_key.starts_with("npm-global:") || ["bun-global", "pnpm-global", "yarn-global", "volta"].contains(&updater.lock_key.as_str());
    if !exact || !installer {
        return None;
    }
    let mut updater = updater.clone();
    // `vp i -g` names the bare package.
    let arg = if vite { updater.args.last_mut()? } else { updater.args.iter_mut().rfind(|arg| arg.ends_with("@latest"))? };
    *arg = format!("{}@{version}", arg.trim_end_matches("@latest"));
    Some(updater)
}

/// The advisory fields an updater adds: `canUpdate`, `canInstallVersion`, `updateCommand` and
/// the message.
pub(super) fn apply_to_advisory(advisory: &mut Value, updater: Option<&Updater>) {
    let Some(updater) = updater else { return };
    advisory["canUpdate"] = updater.runs().into();
    advisory["canInstallVersion"] = targeted(updater, "0.0.0").is_some().into();
    advisory["updateCommand"] = pinned(updater, advisory["latestVersion"].as_str()).command().into();
    if advisory["status"] == "behind_latest" && updater.runs() {
        advisory["message"] = UPDATE_ACTION_MESSAGE.into();
    }
}

// ---- The installation gate (`ProviderInstallationGate`) ----

#[derive(Default)]
struct Gate {
    running: BTreeMap<String, usize>,
    updating: BTreeSet<String>,
}

static GATE: LazyLock<(Mutex<Gate>, Condvar)> = LazyLock::new(Default::default);

/// Provider work on an instance, admitted once no update of its installation is running or
/// waiting; dropping it lets an update proceed.
pub(crate) struct Running(String);

pub(crate) fn enter(instance: &str) -> Running {
    let (lock, changed) = &*GATE;
    let mut gate = changed
        .wait_while(lock.lock().unwrap_or_else(|e| e.into_inner()), |gate| gate.updating.contains(instance))
        .unwrap_or_else(|e| e.into_inner());
    *gate.running.entry(instance.to_owned()).or_default() += 1;
    Running(instance.to_owned())
}

impl Drop for Running {
    fn drop(&mut self) {
        let (lock, changed) = &*GATE;
        let mut gate = lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = gate.running.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                gate.running.remove(&self.0);
            }
        }
        changed.notify_all();
    }
}

/// Runs an installation update after the instances' work in flight, holding back new work.
fn drain<T>(instances: &[String], update: impl FnOnce() -> T) -> T {
    let (lock, changed) = &*GATE;
    {
        let mut gate = changed
            .wait_while(lock.lock().unwrap_or_else(|e| e.into_inner()), |gate| instances.iter().any(|id| gate.updating.contains(id)))
            .unwrap_or_else(|e| e.into_inner());
        gate.updating.extend(instances.iter().cloned());
        drop(changed.wait_while(gate, |gate| instances.iter().any(|id| gate.running.contains_key(id))));
    }
    struct Release<'a>(&'a [String]);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            let (lock, changed) = &*GATE;
            let mut gate = lock.lock().unwrap_or_else(|e| e.into_inner());
            for id in self.0 {
                gate.updating.remove(id);
            }
            changed.notify_all();
        }
    }
    let _release = Release(instances);
    update()
}

// ---- Locks: one update per installation here, and across servers on this machine ----

static RUNNING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static LOCKS: LazyLock<Mutex<BTreeMap<String, std::sync::Arc<Mutex<()>>>>> = LazyLock::new(Default::default);

fn lock_directory() -> PathBuf {
    env::temp_dir().join("t3code-provider-updates")
}

/// The lease Node's `proper-lockfile` takes: a `<file>.lock` directory whose mtime is renewed
/// every 10 seconds and counts as stale after 60.
fn machine_lock_path(lock_key: &str) -> PathBuf {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(lock_key.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    lock_directory().join(format!("{}.lock", &hex[..32]))
}

struct MachineLock {
    path: PathBuf,
    stop: mpsc::Sender<()>,
}

impl Drop for MachineLock {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        let _ = fs::remove_dir(&self.path);
    }
}

/// Without a usable lock directory the update runs anyway, as in Node.
fn machine_lock(lock_key: &str) -> Option<MachineLock> {
    let path = machine_lock_path(lock_key);
    fs::create_dir_all(path.parent()?).ok()?;
    loop {
        match fs::create_dir(&path) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = fs::metadata(&path)
                    .and_then(|meta| meta.modified())
                    .is_ok_and(|modified| SystemTime::now().duration_since(modified).unwrap_or_default() > Duration::from_secs(60));
                if stale {
                    let _ = fs::remove_dir(&path);
                } else {
                    thread::sleep(Duration::from_secs(1));
                }
            }
            Err(_) => return None,
        }
    }
    let (stop, stopped) = mpsc::channel();
    let renewed = path.clone();
    thread::spawn(move || {
        while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(Duration::from_secs(10)) {
            let _ = fs::File::open(&renewed).and_then(|dir| dir.set_modified(SystemTime::now()));
        }
    });
    Some(MachineLock { path, stop })
}

// ---- Running the updater ----

pub(super) struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// `splitOutputLines`: terminal cursor resets count as line ends.
pub(super) fn split_lines(partial: &str, text: &str) -> (Vec<String>, String) {
    let joined = format!("{partial}{text}");
    let joined = regex::Regex::new(r"\x1b\[(?:0*1?G|999D)").map_or(joined.clone(), |pattern| pattern.replace_all(&joined, "\r").into_owned());
    let mut lines: Vec<String> = joined.split("\r\n").flat_map(|part| part.split(['\r', '\n'])).map(str::to_owned).collect();
    let last = lines.pop().unwrap_or_default();
    let skip = last.chars().count().saturating_sub(PARTIAL_LINE_MAX_LENGTH);
    (lines, last.chars().skip(skip).collect())
}

/// `toProgressLine`.
pub(super) fn progress_line(line: &str) -> Option<String> {
    if regex::Regex::new(r"\x1b(?:\[[0-9]*)?$").is_ok_and(|pattern| pattern.is_match(line)) {
        return None;
    }
    let plain = regex::Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")
        .map_or(line.to_owned(), |pattern| pattern.replace_all(line, "").into_owned());
    let text = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }
    Some(if text.chars().count() <= PROGRESS_MAX_LENGTH {
        text
    } else {
        format!("{}…", text.chars().take(PROGRESS_MAX_LENGTH - 1).collect::<String>())
    })
}

/// Runs the updater to its end: killing an installer mid-install leaves the provider half
/// replaced, so there is no timeout. `progress` gets the newest output line at most once a second.
fn run_updater(updater: &Updater, progress: &(dyn Fn(&str) + Sync)) -> Result<Output, String> {
    let name = updater.npm_prefix.as_ref().map_or(updater.executable.as_str(), |_| "npm");
    let executable = if !name.contains(['/', '\\']) {
        version::tool(&updater.environment, name).ok_or_else(|| format!("Failed to run update command {name}: {name} was not found."))?
    } else {
        PathBuf::from(&updater.executable)
    };
    let mut command = Command::new(&executable);
    crate::provider_run::apply_environment(&mut command, &updater.environment);
    command.args(&updater.args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| format!("Failed to run update command {}: {error}", updater.executable))?;
    let latest: Mutex<Option<String>> = Mutex::new(None);
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let done = std::sync::atomic::AtomicBool::new(false);
    let (stdout, stderr) = thread::scope(|scope| {
        let collect = |pipe: Option<Box<dyn Read + Send>>| {
            let latest = &latest;
            scope.spawn(move || {
                let Some(mut pipe) = pipe else { return String::new() };
                let (mut kept, mut partial, mut buffer) = (Vec::new(), String::new(), [0; 8192]);
                while let Ok(read) = pipe.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    let room = OUTPUT_MAX_BYTES.saturating_sub(kept.len());
                    kept.extend_from_slice(&buffer[..read.min(room)]);
                    let (lines, rest) = split_lines(&partial, &String::from_utf8_lossy(&buffer[..read]));
                    partial = rest;
                    if let Some(line) = progress_line(&partial).or_else(|| lines.iter().rev().find_map(|line| progress_line(line))) {
                        *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(line);
                    }
                }
                String::from_utf8_lossy(&kept).into_owned()
            })
        };
        let out = collect(stdout.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
        let err = collect(stderr.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
        scope.spawn(|| {
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                thread::sleep(PROGRESS_INTERVAL);
                if let Some(line) = latest.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    progress(&line);
                }
            }
        });
        let result = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
        done.store(true, std::sync::atomic::Ordering::Release);
        result
    });
    let status = child.wait().map_err(|error| error.to_string())?;
    Ok(Output { code: status.code(), stdout, stderr })
}

fn command_output(output: &Output) -> Option<String> {
    let joined = [output.stderr.as_str(), output.stdout.as_str()].iter().filter(|text| !text.is_empty()).copied().collect::<Vec<_>>().join("\n\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| {
        let mut end = trimmed.len().min(OUTPUT_MAX_BYTES);
        while !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        trimmed[..end].to_owned()
    })
}

/// `failureMessage`: updaters may follow their error with hints, so the last line naming an
/// error wins over the last line.
pub(super) fn failure_message(output: &Output) -> String {
    let summary = match output.code {
        Some(code) if code != 0 => format!("Update command exited with code {code}"),
        _ => "Update command failed".into(),
    };
    let streams: Vec<Vec<String>> = [&output.stderr, &output.stdout]
        .iter()
        .map(|text| text.split(['\r', '\n']).filter_map(progress_line).collect())
        .collect();
    let error = regex::Regex::new(r"(?i)error|fail").ok();
    let reason = streams
        .iter()
        .find_map(|lines| lines.iter().rev().find(|line| error.as_ref().is_some_and(|pattern| pattern.is_match(line))).cloned())
        .or_else(|| streams.iter().find_map(|lines| lines.last().cloned()));
    match reason {
        Some(reason) => format!("{summary}: {reason}"),
        None => format!("{summary}."),
    }
}

// ---- The update ----

static STATES: LazyLock<Mutex<BTreeMap<Key, Value>>> = LazyLock::new(Default::default);

/// Adds the update state the last update left on this instance (`applyProviderUpdateState`).
pub(super) fn apply_state(key: &Key, entry: &mut serde_json::Map<String, Value>) {
    match STATES.lock().unwrap_or_else(|e| e.into_inner()).get(key) {
        Some(state) => entry.insert("updateState".into(), state.clone()),
        None => entry.remove("updateState"),
    };
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn state(status: &str, started_at: Option<&str>, finished_at: Option<&str>, message: &str, output: Option<String>) -> Value {
    json!({"status": status, "startedAt": started_at, "finishedAt": finished_at, "message": message, "output": output})
}

pub(crate) fn error(provider: &str, reason: &str) -> Value {
    json!({"_tag": "ServerProviderUpdateError", "provider": provider, "reason": reason})
}

struct Request {
    dir: PathBuf,
    driver: String,
    instance: String,
    target_version: Option<String>,
}

/// What a probe of an instance found, as its status entry: `installed`, `version`, `status`,
/// `auth` and `message`.
fn probed(dir: &Path, instance: &str) -> Option<Value> {
    super::refresh(dir, Some(instance));
    let statuses = super::STATUSES.lock().unwrap_or_else(|e| e.into_inner());
    let (probed, checked_at) = statuses.get(&(dir.to_owned(), instance.to_owned()))?;
    Some(match probed {
        super::Probed::Codex(status) => status.fields(true, checked_at),
        super::Probed::Claude(status) => status.fields(true, checked_at),
        super::Probed::ConfigurationError(message) => json!({"installed": false, "status": "error", "message": message}),
        _ => return None,
    })
}

fn installed_version(fields: &Value) -> Option<&str> {
    fields["version"].as_str().filter(|version| fields["installed"] == true && !version.is_empty())
}

/// `server.updateProvider`: runs the instance's updater, unless one for its installation is
/// already running, and reports how it went on each enabled instance of that installation. The
/// update outlives a caller that goes away.
pub(crate) fn update_provider(dir: &Path, payload: &Value) -> Result<(), Value> {
    let driver = payload["provider"].as_str().unwrap_or_default().to_owned();
    let instance = payload["instanceId"].as_str().unwrap_or(&driver).to_owned();
    let unsupported = || error(&driver, "This provider does not support one-click updates.");
    let instances = {
        let _settings = crate::serve::provider_configuration::lock_settings();
        crate::provider_jobs::instances(dir)
            .into_iter()
            .filter(|candidate| candidate.provider.driver() == driver)
            .map(|candidate| {
                let environment = crate::serve::provider_configuration::environment(dir, &candidate.id, &candidate.settings).unwrap_or_default();
                let updater = resolve_instance(&candidate, &environment);
                (candidate, updater)
            })
            .collect::<Vec<_>>()
    };
    let updater = instances
        .iter()
        .find(|(candidate, _)| candidate.id == instance)
        .and_then(|(_, updater)| updater.clone())
        .filter(Updater::runs)
        .ok_or_else(unsupported)?;
    let target_key = updater.target_key(&driver);
    // Enabled instances on the installation show its progress; a disabled one is not probed
    // afterwards, so its state would never clear.
    let recipients: Vec<String> = std::iter::once(instance.clone())
        .chain(instances.iter().filter(|(candidate, other)| {
            candidate.id != instance && candidate.enabled && other.as_ref().is_some_and(|other| other.target_key(&driver) == target_key)
        }).map(|(candidate, _)| candidate.id.clone()))
        .collect();
    let sharing: Vec<String> = std::iter::once(instance.clone())
        .chain(instances.iter().filter(|(candidate, other)| {
            candidate.id != instance && other.as_ref().is_some_and(|other| other.lock_key == updater.lock_key)
        }).map(|(candidate, _)| candidate.id.clone()))
        .collect();
    if !RUNNING.lock().unwrap_or_else(|e| e.into_inner()).insert(target_key.clone()) {
        return Err(error(&driver, "An update is already running for this provider."));
    }
    let request = Request { dir: dir.to_owned(), driver, instance, target_version: payload["targetVersion"].as_str().map(str::to_owned) };
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let set = |value: Option<Value>| {
            let mut states = STATES.lock().unwrap_or_else(|e| e.into_inner());
            for id in &recipients {
                let key = (request.dir.clone(), id.clone());
                match &value {
                    Some(value) => states.insert(key, value.clone()),
                    None => states.remove(&key),
                };
            }
            drop(states);
            super::changed();
        };
        set(Some(state("queued", None, None, "Waiting for another provider update to finish.", None)));
        let lock = LOCKS.lock().unwrap_or_else(|e| e.into_inner()).entry(updater.lock_key.clone()).or_default().clone();
        {
            let _local = lock.lock().unwrap_or_else(|e| e.into_inner());
            let _machine = machine_lock(&updater.lock_key);
            set(Some(run(&request, &updater, &sharing, &|value| set(Some(value)))));
        }
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).remove(&target_key);
        let _ = done.send(());
    });
    let _ = finished.recv();
    Ok(())
}

fn run(request: &Request, updater: &Updater, sharing: &[String], set: &(dyn Fn(Value) + Sync)) -> Value {
    let started_at = now();
    let running = |message: &str| set(state("running", Some(&started_at), None, message, None));
    let failed = |message: &str, output: Option<String>| state("failed", Some(&started_at), Some(&now()), message, output);
    running("Checking for the latest version");

    // The executable may have changed since the request was made.
    let fresh = {
        let _settings = crate::serve::provider_configuration::lock_settings();
        crate::provider_jobs::instances(&request.dir).into_iter().find(|candidate| candidate.id == request.instance).and_then(|candidate| {
            let environment = crate::serve::provider_configuration::environment(&request.dir, &candidate.id, &candidate.settings).ok()?;
            resolve_instance(&candidate, &environment)
        })
    };
    let Some(fresh) = fresh.filter(|fresh| fresh.lock_key == updater.lock_key) else {
        return failed("Provider installation changed. Refresh and try again.", None);
    };
    let target = request.target_version.as_deref();
    let lookup = || latest(&request.dir, &request.driver, Some(&fresh), &fresh.environment, true);
    let candidate = target.map(str::to_owned).or_else(lookup);
    let rating = version::compatibility(&request.driver, candidate.as_deref());
    let command = match target {
        // Only the release the compatibility policy recommends installs by name.
        Some(target) => targeted(&fresh, target).filter(|_| {
            rating.as_ref().is_some_and(|rating| rating["recommendedVersion"] == target && rating["status"] == "supported")
        }),
        None => Some(pinned(&fresh, candidate.as_deref())),
    };
    let Some(command) = command.filter(|_| {
        target.is_some() || rating.as_ref().is_none_or(|rating| rating["status"] != "broken" && rating["status"] != "unsupported")
    }) else {
        return failed(match target {
            Some(_) => "This version is no longer recommended or this installer cannot install a specific version. Refresh provider settings.",
            None => "The latest provider version is incompatible with this Appz Studio release. Review provider settings.",
        }, None);
    };
    let current = |fields: &Value, latest: Option<&str>| {
        let advisory = version::advisory(installed_version(fields), latest.map(|version| version::Latest {
            version: Some(version.to_owned()), checked_at: String::new(), install_path: None,
        }).as_ref(), "");
        advisory["status"] == "current"
    };
    if target.is_none()
        && let Some(fields) = probed(&request.dir, &request.instance)
        && fields["status"] != "error"
        && current(&fields, lookup().as_deref())
    {
        return state("succeeded", Some(&started_at), Some(&now()), "Already up to date.", None);
    }

    running("Waiting for running provider work to finish.");
    let output = drain(sharing, || {
        running(&format!("Running {}", describe(&command)));
        run_updater(&command, &|line| running(line))
    });
    let output = match output {
        Ok(output) => output,
        Err(message) => return failed(&message, None),
    };
    let finished_at = now();
    if output.code != Some(0) {
        use crate::observability::{Exit, Kind, Level, Span};
        let span = Span::start("ProviderMaintenanceRunner.updateProvider", Kind::Internal, json!({"provider.driver": request.driver}), None);
        span.log(Level::Warn, "Provider update command failed", json!({
            "provider": request.driver, "command": describe(&fresh), "exitCode": output.code, "output": command_output(&output),
        }));
        span.finish(Exit::Success);
        return state("failed", Some(&started_at), Some(&finished_at), &failure_message(&output), command_output(&output));
    }

    running("Verifying the installed version");
    let fields = probed(&request.dir, &request.instance);
    let latest = lookup();
    let could_not_verify = fields.as_ref().is_none_or(|fields| {
        fields["installed"] != true
            || (fields["status"] == "error" && (fields["auth"]["status"] != "unauthenticated" || installed_version(fields).is_none()))
            || target.is_some_and(|target| installed_version(fields).map(|version| version.strip_prefix('v').unwrap_or(version)) != Some(target))
    });
    let startup_failure = fields.as_ref().filter(|fields| fields["status"] == "error").and_then(|fields| fields["message"].as_str()).map(str::trim).filter(|message| !message.is_empty());
    let still_outdated = target.is_none() && fields.as_ref().is_some_and(|fields| {
        let advisory = version::advisory(installed_version(fields), latest.as_ref().map(|version| version::Latest {
            version: Some(version.clone()), checked_at: String::new(), install_path: None,
        }).as_ref(), "");
        advisory["status"] == "behind_latest"
    });
    let (status, message) = match (could_not_verify, startup_failure, still_outdated) {
        (true, Some(failure), _) => ("unchanged", format!("Update command completed, but the provider cannot start: {failure}")),
        (true, None, _) => ("unchanged", "Update command completed, but Appz Studio could not verify the provider version.".into()),
        (false, _, true) => ("unchanged", "Update command completed, but Appz Studio still detects an outdated provider version.".into()),
        _ => ("succeeded", "Provider updated.".into()),
    };
    state(status, Some(&started_at), Some(&finished_at), &message, command_output(&output))
}

fn describe(updater: &Updater) -> String {
    let executable = updater.executable.rsplit(['/', '\\']).next().filter(|name| !name.is_empty()).unwrap_or(&updater.executable);
    std::iter::once(executable).chain(updater.args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
