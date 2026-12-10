//! The status of an Antigravity instance: a port of `checkAntigravityProvider`
//! (apps/server/src/provider/AntigravityProvider.ts) with the driver's health probe
//! (Drivers/AntigravityDriver.ts) and `AntigravityInstallation.resolve`, adapted from Ferrum's
//! `provider_status/antigravity.rs` (MIT, Portions Copyright T3 Tools Inc.).
//!
//! The probe never starts the runtime, a PyInstaller bundle that unpacks about 1 GB per launch:
//! it checks the sign-in settings and finds the runtime on disk (a custom executable, the managed
//! install under `<base>/tools/antigravity-acp/<platform>-<arch>`, or `agy` on PATH). The
//! account, models, runtime modes and slash commands come from the sessions turns open
//! (`onSessionStarted`, `onConfigOptionsUpdated`, `onAvailableCommands`), which
//! [`session_started`] and [`session_update`] record.
//!
//! Not ported yet: sign-in from settings, the managed runtime's install and update, skills,
//! text generation, and the model refresh that opens a catalog session.
mod usage;
pub(crate) use usage::usage_limits;

use super::semver::satisfies_range;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

const RECORD_MAX_BYTES: u64 = 8 * 1024;
const SIGN_IN_MESSAGE: &str = "Sign in with Google to use Antigravity.";
const AUTH_UNCHECKED_MESSAGE: &str =
    "Antigravity is installed. Google account access is not checked yet.";
/// `ANTIGRAVITY_DEFAULT_MODEL`: the alias of the session's current model.
pub(crate) const DEFAULT_MODEL_ALIAS: &str = "antigravity-default";
/// `RUNTIME_MODES_WITHOUT_AUTO`.
const RUNTIME_MODES_WITHOUT_AUTO: [&str; 3] =
    ["approval-required", "auto-accept-edits", "full-access"];
const RUNTIME_MODES_WITH_AUTO: [&str; 4] = [
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];
/// `OPEN_MODEL_ACCESS_RELEASE`: `agy acp` 1.5.1 offers every model to every ACP client; older
/// runtimes allowlist editors.
const OPEN_MODEL_ACCESS_RELEASE: (u64, u64, u64) = (1, 5, 1);
const MAX_WORKSPACE_SNAPSHOTS: usize = 32;
const MAX_OPTION_CHOICES: usize = 64;
const MAX_TEXT_LENGTH: usize = 256;
const MAX_DESCRIPTION_LENGTH: usize = 1_024;
/// `SECRET_REDACTED`: what settings.json holds for a credential kept in the secret store.
pub(crate) const SECRET_REDACTED: &str = "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}";

/// The instance's sign-in settings (`AntigravityAuthConfig`).
#[derive(Clone)]
pub(crate) struct Auth {
    pub(crate) method: String,
    pub(crate) api_key: String,
    pub(crate) gcp_project: String,
    pub(crate) gcp_location: String,
}

impl Auth {
    pub(crate) fn of(config: &Value) -> Self {
        let text = |key: &str| config[key].as_str().unwrap_or("").trim().to_owned();
        Self {
            method: config["authMethod"]
                .as_str()
                .filter(|method| !method.is_empty())
                .unwrap_or("oauth-personal")
                .to_owned(),
            // `settingsSecretLiteral`: a reference names a secret, not a key.
            api_key: config["apiKey"].as_str().unwrap_or("").to_owned(),
            gcp_project: text("gcpProject"),
            gcp_location: text("gcpLocation"),
        }
    }

    /// `antigravityAuthLabel`.
    fn label(&self) -> &'static str {
        match self.method.as_str() {
            "oauth-business" => "Gemini Enterprise",
            "gemini-api-key" => "Gemini API key",
            "agent-platform" => "Agent Platform",
            _ => "Google account",
        }
    }

    /// `antigravityAuthConfigIssue`.
    pub(crate) fn config_issue(&self) -> Option<&'static str> {
        let gcp = !self.gcp_project.is_empty() && !self.gcp_location.is_empty();
        match self.method.as_str() {
            "oauth-business" if !gcp => Some(
                "Gemini Enterprise needs a GCP project and location in the Antigravity provider settings.",
            ),
            "gemini-api-key" if self.api_key.is_empty() => {
                Some("Enter a Gemini API key in the Antigravity provider settings.")
            }
            "agent-platform" if self.api_key.is_empty() && !gcp => Some(
                "Agent Platform needs an API key, or a GCP project and location, in the Antigravity provider settings.",
            ),
            _ => None,
        }
    }

    fn uses_credentials(&self) -> bool {
        matches!(self.method.as_str(), "gemini-api-key" | "agent-platform")
    }
}

// ---------------------------------------------------------------------------
// Compatibility

/// `resolveProviderCompatibility` for Antigravity over the bundled manifest: the rating of
/// `version` by the policy for this Appz Studio release, and the version it recommends.
fn advisory(version: &str) -> Option<(String, Option<String>)> {
    let manifest: Value =
        serde_json::from_str(crate::provider_jobs::MODEL_MANIFEST).unwrap_or(Value::Null);
    let policy = manifest["compatibility"]
        .as_array()?
        .iter()
        .find(|policy| {
            policy["driver"] == "antigravity"
                && policy["t3CodeRange"]
                    .as_str()
                    .is_some_and(|range| satisfies_range(env!("CARGO_PKG_VERSION"), range))
        })?;
    let unprefixed = version.strip_prefix('v').unwrap_or(version);
    let stable = policy["versionPattern"]
        .as_str()
        .and_then(|pattern| regex::Regex::new(pattern).ok())
        .and_then(|pattern| {
            pattern
                .captures(unprefixed)?
                .get(1)
                .map(|m| m.as_str().to_owned())
        })
        .filter(|stable| !stable.is_empty())
        .unwrap_or_else(|| unprefixed.to_owned());
    let plain = stable.split('.').count() == 3
        && stable
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    let status = if plain {
        policy["ranges"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| {
                entry["range"]
                    .as_str()
                    .is_some_and(|range| satisfies_range(&stable, range))
            })
            .and_then(|entry| entry["status"].as_str())
            .unwrap_or("unknown")
    } else {
        "unknown"
    };
    let recommended = policy["recommendedVersion"]
        .as_str()
        .or(policy["recommendedRange"].as_str())
        .map(str::to_owned);
    Some((status.to_owned(), recommended))
}

/// `parseAntigravityVersion`.
pub(crate) fn runtime_version(version: &str) -> Option<(u64, u64, u64)> {
    static VERSION: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(?:v|agy_acp_server_)?(\d+)\.(\d+)\.(\d+)").unwrap());
    let parts = VERSION.captures(version.trim())?;
    Some((
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
        parts[3].parse().ok()?,
    ))
}

/// The driver's `runtimeIncompatibility`: why a runtime that reported `version` cannot serve T3
/// Code (`brokenRuntimeError`, then `antigravityServesT3Code`).
pub(crate) fn runtime_refusal(version: &str, executable: &Executable) -> Option<String> {
    let action = if executable.managed {
        "Update it in Antigravity setup".to_owned()
    } else {
        format!(
            "Update the Antigravity executable at {}",
            executable.path.display()
        )
    };
    if let Some((status, recommended)) = advisory(version)
        && status == "broken"
    {
        let target = recommended.unwrap_or_else(|| "a newer version".into());
        return Some(format!(
            "Antigravity {version} does not work with this Appz Studio release. {action} to {target}, then retry."
        ));
    }
    let (major, minor, patch) = OPEN_MODEL_ACCESS_RELEASE;
    runtime_version(version)
        .is_some_and(|parsed| parsed < OPEN_MODEL_ACCESS_RELEASE)
        .then(|| {
            format!(
                "Antigravity {version} only serves allowlisted editors, not Appz Studio. {action} to {major}.{minor}.{patch} or newer, then retry."
            )
        })
}

// ---------------------------------------------------------------------------
// Installation

/// Node's `process.platform` and `process.arch`.
fn target() -> (&'static str, &'static str) {
    let platform = match env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    (platform, arch)
}

/// A resolved runtime (`AntigravityExecutable`): what to run, its version when known before it
/// answers `initialize`, and whether it is the managed install.
#[derive(Clone, Debug)]
pub(crate) struct Executable {
    pub(crate) path: PathBuf,
    pub(crate) version: Option<String>,
    pub(crate) managed: bool,
}

fn executable_file(path: &Path, bytes: Option<u64>) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| {
        #[cfg(unix)]
        let runnable = {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let runnable = true;
        meta.is_file() && bytes.is_none_or(|bytes| meta.len() == bytes) && runnable
    })
}

fn read_failure() -> String {
    "Could not read the Antigravity installation. Reinstall it or set a custom executable path."
        .into()
}

fn read_record(path: &Path) -> Result<Value, String> {
    let meta = std::fs::metadata(path).map_err(|_| read_failure())?;
    if !meta.is_file() || meta.len() > RECORD_MAX_BYTES {
        return Err("The managed runtime record is invalid. Reinstall Antigravity.".into());
    }
    let text = std::fs::read_to_string(path).map_err(|_| read_failure())?;
    serde_json::from_str(&text).map_err(|_| read_failure())
}

fn release_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

fn cli_name() -> &'static str {
    if cfg!(windows) {
        "agy.exe"
    } else {
        "antigravity"
    }
}

/// `completedRelease`: the managed release `release`, complete on disk.
fn completed_release(versions: &Path, release: &str) -> Result<Executable, String> {
    let directory = versions.join(release);
    let record = read_record(&directory.join(".install-complete.json"))?;
    let valid_shape = release_id(&record["releaseId"]).is_some()
        && record["version"].is_string()
        && record["executable"]["name"].is_string()
        && record["executable"]["bytes"].is_number()
        && (record["harness"].is_null()
            || (record["harness"]["name"].is_string() && record["harness"]["bytes"].is_number()));
    if !valid_shape {
        return Err(read_failure());
    }
    let version = record["version"].as_str().unwrap_or("");
    // Releases before the Antigravity CLI (an ACP server with a harness) no longer run.
    if record["releaseId"] == release && record["executable"]["name"] != cli_name() {
        return Err(format!(
            "Antigravity {version} predates the Antigravity CLI and no longer works with this Appz Studio release. Update it in Antigravity setup."
        ));
    }
    let bytes = record["executable"]["bytes"]
        .as_f64()
        .filter(|b| b.fract() == 0.0 && *b > 0.0 && *b <= 9_007_199_254_740_991.0)
        .map(|b| b as u64);
    let executable = directory.join(cli_name());
    if record["releaseId"] != release
        || bytes.is_none()
        || version.trim().is_empty()
        || !executable_file(&executable, bytes)
    {
        return Err("The managed Antigravity runtime is incomplete. Reinstall it.".into());
    }
    Ok(Executable {
        path: executable,
        version: Some(version.to_owned()),
        managed: true,
    })
}

/// `isAntigravityCli`.
fn is_cli(paths: &[&Path]) -> bool {
    static CLI: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(?:agy|antigravity)(?:\.(?:exe|cmd|bat))?$").unwrap()
    });
    paths.iter().any(|path| {
        path.file_name()
            .is_some_and(|name| CLI.is_match(&name.to_string_lossy()))
    })
}

/// `fromExternal`: the first candidate that is an executable file and the agy CLI. A candidate
/// inside the managed versions folder is never run from outside the install.
fn from_external(candidates: &[PathBuf], versions: &Path) -> Option<Executable> {
    let real_versions = std::fs::canonicalize(versions).ok();
    for candidate in candidates {
        if !executable_file(candidate, None) {
            continue;
        }
        let real = std::fs::canonicalize(candidate).ok()?;
        if let Some(root) = &real_versions
            && real.starts_with(root)
        {
            return None;
        }
        // The candidate as found, not its real path, so version-manager shims work.
        if is_cli(&[candidate, &real]) {
            return Some(Executable {
                path: candidate.clone(),
                version: None,
                managed: false,
            });
        }
    }
    None
}

/// `resolveCommandPath` for a path, or for each PATH entry (`commandCandidates`): Windows tries
/// the PATHEXT extensions of a name without one.
pub(crate) fn command_candidates(command: &str) -> Vec<PathBuf> {
    command_candidates_on_path(command, None)
}

fn command_candidates_on_path(command: &str, path: Option<&str>) -> Vec<PathBuf> {
    let with_extensions = |path: PathBuf| -> Vec<PathBuf> {
        if !cfg!(windows) || path.extension().is_some() {
            return vec![path];
        }
        let extensions = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        extensions
            .split(';')
            .filter(|ext| !ext.is_empty())
            .map(|ext| PathBuf::from(format!("{}{}", path.display(), ext.to_lowercase())))
            .collect()
    };
    let first_file = |path: PathBuf| with_extensions(path).into_iter().find(|p| p.is_file());
    if command.contains('/') || command.contains('\\') {
        return std::path::absolute(command)
            .ok()
            .and_then(first_file)
            .into_iter()
            .collect();
    }
    let search_path = path.map(std::ffi::OsString::from)
        .or_else(|| env::var_os("PATH")).unwrap_or_default();
    env::split_paths(&search_path)
        .filter(|entry| !entry.as_os_str().is_empty() && (path.is_none() || entry.is_absolute()))
        .filter_map(|entry| first_file(entry.join(command)))
        .filter_map(|path| std::path::absolute(path).ok())
        .collect()
}

/// `expandHomePath`.
fn expand_home(path: &str) -> String {
    let home = env::home_dir().map(|home| home.display().to_string());
    match (path, home) {
        ("~", Some(home)) => home,
        (path, Some(home)) if path.starts_with("~/") || path.starts_with("~\\") => {
            format!("{home}{}", &path[1..])
        }
        (path, _) => path.to_owned(),
    }
}

/// `AntigravityInstallation.resolve`: the custom executable, else the managed install, else `agy`
/// on PATH. `base` is the T3 home (the state folder's parent).
pub(crate) fn resolve_executable(
    base: &Path, binary_path: &str, environment: &[(String, String)],
) -> Result<Executable, String> {
    let path = crate::provider_run::instance_path(environment);
    let (platform, arch) = target();
    let managed = base
        .join("tools")
        .join("antigravity-acp")
        .join(format!("{platform}-{arch}"));
    let versions = managed.join("versions");
    let override_path = expand_home(binary_path.trim());
    if !override_path.is_empty() {
        return from_external(&command_candidates_on_path(&override_path, path), &versions).ok_or_else(|| {
            "The custom Antigravity executable is missing or not executable, or it is not the agy CLI."
                .into()
        });
    }
    let active = managed.join("active.json");
    if active.exists() {
        let record = read_record(&active)?;
        let release = release_id(&record["releaseId"]).ok_or_else(read_failure)?;
        let installed = completed_release(&versions, release)?;
        let version = installed.version.clone().unwrap_or_default();
        // `isWithdrawn`.
        if advisory(&version)
            .is_some_and(|(status, _)| matches!(status.as_str(), "broken" | "unsupported"))
        {
            return Err(format!(
                "Antigravity {version} no longer works with this Appz Studio release. Update it in Antigravity setup."
            ));
        }
        return Ok(installed);
    }
    if let Some(found) = from_external(&command_candidates_on_path("agy", path), &versions) {
        return Ok(found);
    }
    let supported =
        matches!(platform, "darwin" | "linux" | "win32") && matches!(arch, "x64" | "arm64");
    Err(if supported {
        "Antigravity ACP runtime is not installed. Install it in this environment's provider settings or set a custom ACP executable path. The Antigravity app, IDE, and CLI are separate installations.".into()
    } else {
        format!(
            "Google does not publish an Antigravity runtime for {platform}-{arch}. Use a supported environment or a custom executable."
        )
    })
}

/// `resolveAntigravityInstanceDirectories(...).profile`: hashed so that ids differing only in
/// case stay apart on case-insensitive file systems.
pub(crate) fn profile_directory(state_dir: &Path, instance: &str) -> PathBuf {
    let key: String = Sha256::digest(instance.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    state_dir.join("providers").join("antigravity").join(key)
}

fn runtime_modes_path(state_dir: &Path, instance: &str) -> PathBuf {
    profile_directory(state_dir, instance).join("t3-runtime-modes.json")
}

/// The runtime modes the last session offered, saved because only a session reports whether agy
/// offers Auto (`t3-runtime-modes.json`, kept for the sign-in method it was saved under).
fn remembered_modes(state_dir: &Path, instance: &str, method: &str) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(runtime_modes_path(state_dir, instance)).ok()?;
    let saved: Value = serde_json::from_str(&text).ok()?;
    if saved["authMethod"] != method {
        return None;
    }
    saved["modes"]
        .as_array()?
        .iter()
        .map(|mode| {
            mode.as_str()
                .filter(|mode| RUNTIME_MODES_WITH_AUTO.contains(mode))
                .map(str::to_owned)
        })
        .collect()
}

/// `rememberRuntimeModes`: written only when they change; a failure is only logged in Node.
fn remember_modes(state_dir: &Path, instance: &str, method: &str, modes: &[&str]) {
    if remembered_modes(state_dir, instance, method)
        .is_some_and(|saved| saved.iter().map(String::as_str).eq(modes.iter().copied()))
    {
        return;
    }
    let path = runtime_modes_path(state_dir, instance);
    let contents = json!({"authMethod":method,"modes":modes}).to_string();
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_ok()
    {
        let temporary = path.with_extension("json.tmp");
        if std::fs::write(&temporary, contents).is_ok() {
            let _ = std::fs::rename(&temporary, &path);
        }
    }
}

// ---------------------------------------------------------------------------
// What sessions reported

type ThinkingLevels = HashMap<String, Option<Value>>;

/// What Antigravity sessions told the provider (the reference provider's own draft, which its
/// health checks update rather than replace).
#[derive(Clone, Debug, Default)]
struct Session {
    /// The instance's settings when a session reported; other settings make a new provider.
    fingerprint: Value,
    /// A session started (`onSessionStarted`); false once one asked to sign in
    /// (`onAuthRequired`).
    signed_in: bool,
    /// A session asked to sign in, and none started since.
    signed_out: bool,
    /// `initialize`'s `agentInfo.version`.
    version: Option<String>,
    models: Vec<Value>,
    runtime_modes: Vec<&'static str>,
    slash_commands: Vec<Value>,
    /// The folders sessions ran in, with their slash commands (`workspaceSnapshots`).
    workspaces: Vec<(String, Vec<Value>)>,
    /// The thinking options each model reported when selected; `None` means it has none.
    thinking_levels: ThinkingLevels,
    default_model: Option<String>,
}

type Key = (PathBuf, String);
static SESSIONS: LazyLock<Mutex<BTreeMap<Key, Session>>> = LazyLock::new(Mutex::default);

fn with_session(dir: &Path, instance: &str, config: &Value, change: impl FnOnce(&mut Session)) {
    {
        let mut sessions = SESSIONS.lock().unwrap_or_else(|error| error.into_inner());
        let session = sessions
            .entry((dir.to_owned(), instance.to_owned()))
            .or_default();
        if session.fingerprint != *config {
            *session = Session {
                fingerprint: config.clone(),
                ..Session::default()
            };
        }
        change(session);
    }
    super::changed();
}

/// `onSessionStarted`: the session's account, version, runtime modes and models. A resumed
/// session's current model is a thread's own, not the account's default.
pub(crate) fn session_started(
    dir: &Path,
    instance: &str,
    config: &Value,
    initialized: &Value,
    setup: &Value,
    cwd: &str,
    resumed: bool,
) {
    let method = Auth::of(config).method;
    let modes = runtime_modes(setup);
    remember_modes(dir, instance, &method, &modes);
    with_session(dir, instance, config, |session| {
        let options = setup["configOptions"].as_array().map(Vec::as_slice);
        if !resumed
            && let Some(slug) = selected_model(setup, options).filter(|slug| !slug.is_empty())
        {
            session.default_model = Some(slug.to_owned());
        }
        observe_thinking_levels(&mut session.thinking_levels, options, !resumed);
        session.signed_in = true;
        session.signed_out = false;
        if let Some(version) = initialized["agentInfo"]["version"]
            .as_str()
            .filter(|version| !version.is_empty())
        {
            session.version = Some(version.to_owned());
        }
        session.runtime_modes = modes;
        session.models = build_models(
            setup,
            &session.thinking_levels,
            session.default_model.as_deref(),
            !resumed,
        );
        let commands = session
            .workspaces
            .iter()
            .find(|(folder, _)| folder == cwd)
            .map_or_else(
                || session.slash_commands.clone(),
                |(_, commands)| commands.clone(),
            );
        session.workspaces.retain(|(folder, _)| folder != cwd);
        session.workspaces.push((cwd.to_owned(), commands));
        let excess = session
            .workspaces
            .len()
            .saturating_sub(MAX_WORKSPACE_SNAPSHOTS);
        session.workspaces.drain(..excess);
    });
}

/// A session update for the provider: `config_option_update` (`onConfigOptionsUpdated`, whose
/// live levels are a thread's own) and `available_commands_update` (`onAvailableCommands`).
pub(crate) fn session_update(
    dir: &Path,
    instance: &str,
    config: &Value,
    update: &Value,
    cwd: &str,
) {
    match update["sessionUpdate"].as_str() {
        Some("config_option_update") => {
            let Some(options) = update["configOptions"].as_array() else {
                return;
            };
            with_session(dir, instance, config, |session| {
                observe_thinking_levels(&mut session.thinking_levels, Some(options), false);
                if session.signed_in {
                    session.models = build_models(
                        &json!({"configOptions":options}),
                        &session.thinking_levels,
                        session.default_model.as_deref(),
                        false,
                    );
                }
            });
        }
        Some("available_commands_update") => {
            let commands = native_commands(&update["availableCommands"]);
            with_session(dir, instance, config, |session| {
                if !session.signed_in {
                    return;
                }
                session.slash_commands = commands.clone();
                session.workspaces.retain(|(folder, _)| folder != cwd);
                session.workspaces.push((cwd.to_owned(), commands));
                let excess = session
                    .workspaces
                    .len()
                    .saturating_sub(MAX_WORKSPACE_SNAPSHOTS);
                session.workspaces.drain(..excess);
            });
        }
        _ => {}
    }
}

/// `onAuthRequired` (`clearAccountMetadata`): signed out, without models or commands.
pub(crate) fn sign_in_required(dir: &Path, instance: &str, config: &Value) {
    remember_modes(
        dir,
        instance,
        &Auth::of(config).method,
        &RUNTIME_MODES_WITHOUT_AUTO,
    );
    with_session(dir, instance, config, |session| {
        *session = Session {
            fingerprint: session.fingerprint.clone(),
            version: session.version.clone(),
            runtime_modes: RUNTIME_MODES_WITHOUT_AUTO.to_vec(),
            signed_out: true,
            ..Session::default()
        };
    });
}

/// `nativeCommands`: each named command once, with its description and input hint.
fn native_commands(commands: &Value) -> Vec<Value> {
    let mut seen = HashSet::new();
    commands
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|command| {
            let name = command["name"].as_str()?;
            if name.trim().is_empty() || !seen.insert(name.to_owned()) {
                return None;
            }
            let mut entry = Map::new();
            entry.insert("name".into(), name.into());
            let description = command["description"].as_str().unwrap_or("").trim();
            if !description.is_empty() {
                entry.insert("description".into(), description.into());
            }
            let hint = command["input"]["hint"].as_str().unwrap_or("").trim();
            if !hint.is_empty() {
                entry.insert("input".into(), json!({"hint":hint}));
            }
            Some(Value::Object(entry))
        })
        .collect()
}

/// `antigravityThinkingConfig`: the session's thinking level option.
pub(crate) fn thinking_config(options: Option<&[Value]>) -> Option<&Value> {
    options?
        .iter()
        .find(|option| option["category"] == "thought_level")
        .filter(|option| option["type"] == "select")
}

/// The session's model option (`id` or `category` "model").
fn model_config(options: Option<&[Value]>) -> Option<&Value> {
    options?
        .iter()
        .find(|option| option["id"] == "model" || option["category"] == "model")
}

/// A select option's choices, groups flattened.
fn flatten_choices(option: &Value) -> Vec<&Value> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| match entry.get("value") {
            Some(_) => vec![entry],
            None => entry["options"].as_array().into_iter().flatten().collect(),
        })
        .collect()
}

/// `observeThinkingLevels`: the selected model's thinking options; a live session keeps the
/// level known for a model unless its listing changed (`mergeLiveThinkingConfig`).
fn observe_thinking_levels(
    levels: &mut ThinkingLevels,
    options: Option<&[Value]>,
    authoritative: bool,
) {
    let Some(model) = model_config(options).filter(|model| model["type"] == "select") else {
        return;
    };
    let Some(current) = model["currentValue"].as_str().filter(|c| !c.is_empty()) else {
        return;
    };
    let next = thinking_config(options);
    if authoritative {
        levels.insert(current.to_owned(), next.cloned());
        return;
    }
    let Some(known) = levels.get_mut(current) else {
        return;
    };
    match (known.as_ref(), next) {
        (_, None) => *known = None,
        // `null` → a listing: undefined, so the entry stays.
        (None, Some(_)) => {}
        (Some(old), Some(new)) => {
            let mut merged = new.clone();
            if flatten_choices(new)
                .iter()
                .any(|choice| choice["value"] == old["currentValue"])
            {
                merged["currentValue"] = old["currentValue"].clone();
            }
            *known = Some(merged);
        }
    }
}

fn bounded_text(value: &Value, maximum: usize) -> String {
    value
        .as_str()
        .unwrap_or("")
        .trim()
        .chars()
        .take(maximum)
        .collect()
}

fn bounded_opaque(value: &str, maximum: usize) -> Option<String> {
    (!value.is_empty() && value == value.trim() && value.encode_utf16().count() <= maximum)
        .then(|| value.to_owned())
}

fn choice_id(value: &str) -> Option<String> {
    if value.is_empty() {
        Some("_t3/empty".into())
    } else {
        bounded_opaque(value, MAX_TEXT_LENGTH)
    }
}

/// `acpProviderOptionDescriptors` of the thinking level option alone: its select descriptor, if
/// it has choices.
fn thinking_descriptor(option: &Value) -> Option<Value> {
    if matches!(
        option["category"].as_str(),
        Some("model" | "collaboration_mode")
    ) || option["type"] == "boolean"
    {
        return None;
    }
    let id = bounded_opaque(option["id"].as_str()?, MAX_TEXT_LENGTH)?;
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    for candidate in flatten_choices(option) {
        let Some(choice) = candidate["value"].as_str().and_then(choice_id) else {
            continue;
        };
        if !seen.insert(choice.clone()) {
            continue;
        }
        let label = bounded_text(&candidate["name"], MAX_TEXT_LENGTH);
        let mut entry = Map::new();
        entry.insert("id".into(), json!(choice));
        entry.insert(
            "label".into(),
            json!(if label.is_empty() {
                choice.clone()
            } else {
                label
            }),
        );
        let description = bounded_text(&candidate["description"], MAX_DESCRIPTION_LENGTH);
        if !description.is_empty() {
            entry.insert("description".into(), json!(description));
        }
        choices.push(Value::Object(entry));
        if choices.len() == MAX_OPTION_CHOICES {
            break;
        }
    }
    if choices.is_empty() {
        return None;
    }
    let mut descriptor = Map::new();
    let label = bounded_text(&option["name"], MAX_TEXT_LENGTH);
    descriptor.insert("id".into(), json!(id));
    descriptor.insert(
        "label".into(),
        json!(if label.is_empty() { id.clone() } else { label }),
    );
    let description = bounded_text(&option["description"], MAX_DESCRIPTION_LENGTH);
    if !description.is_empty() {
        descriptor.insert("description".into(), json!(description));
    }
    descriptor.insert("type".into(), json!("select"));
    let current = option["currentValue"].as_str().and_then(choice_id);
    let listed = current
        .as_ref()
        .is_some_and(|current| choices.iter().any(|c| c["id"] == current.as_str()));
    descriptor.insert("options".into(), Value::Array(choices));
    if listed {
        descriptor.insert("currentValue".into(), json!(current));
    }
    descriptor.insert("role".into(), json!("reasoning"));
    Some(Value::Object(descriptor))
}

fn selected_model<'a>(setup: &'a Value, options: Option<&'a [Value]>) -> Option<&'a str> {
    match model_config(options) {
        Some(config) if config["type"] == "select" => config["currentValue"].as_str(),
        _ => setup["models"]["currentModelId"].as_str(),
    }
}

/// `buildAntigravityModelsFromSession`: the session's models (its model option, else
/// `models.availableModels`), each once, a later model of the same name labelled with its id,
/// with the thinking levels it reported.
fn build_models(
    setup: &Value,
    thinking_levels: &ThinkingLevels,
    default_model: Option<&str>,
    authoritative: bool,
) -> Vec<Value> {
    let options = setup["configOptions"].as_array().map(Vec::as_slice);
    let config = model_config(options);
    let current = selected_model(setup, options);
    let entries: Vec<(String, String)> = match config {
        Some(select) if select["type"] == "select" => flatten_choices(select)
            .into_iter()
            .filter_map(|entry| {
                Some((
                    entry["value"].as_str()?.to_owned(),
                    entry["name"].as_str().unwrap_or("").to_owned(),
                ))
            })
            .collect(),
        Some(_) => Vec::new(),
        None => setup["models"]["availableModels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| {
                Some((
                    model["modelId"].as_str()?.to_owned(),
                    model["name"].as_str().unwrap_or("").to_owned(),
                ))
            })
            .collect(),
    };
    let default_model = match default_model {
        Some(slug) if entries.iter().any(|(value, _)| value == slug) => Some(slug),
        Some(_) => current,
        None if authoritative => current,
        None => None,
    };
    let current_thinking = thinking_config(options);
    let mut seen = HashSet::new();
    let mut names = HashSet::new();
    let mut models = Vec::new();
    for (value, name) in entries {
        if value.trim().is_empty() || !seen.insert(value.clone()) {
            continue;
        }
        let base_name = if name.trim().is_empty() {
            value.clone()
        } else {
            name
        };
        let label = if names.contains(&base_name) {
            format!("{base_name} ({value})")
        } else {
            base_name.clone()
        };
        names.insert(base_name);
        let observed = if authoritative && Some(value.as_str()) == current {
            current_thinking
        } else {
            thinking_levels.get(&value).and_then(Option::as_ref)
        };
        let mut model = Map::new();
        model.insert("slug".into(), json!(value));
        model.insert("name".into(), json!(label));
        model.insert("isCustom".into(), json!(false));
        if Some(value.as_str()) == default_model {
            model.insert("isDefault".into(), json!(true));
            model.insert("aliases".into(), json!([DEFAULT_MODEL_ALIAS]));
        }
        model.insert(
            "capabilities".into(),
            json!({"optionDescriptors":observed.and_then(thinking_descriptor).into_iter().collect::<Vec<_>>()}),
        );
        models.push(Value::Object(model));
    }
    models
}

/// `antigravityRuntimeModes` (with `parseSessionModeState`): Auto only where the session offers
/// agy's own.
fn runtime_modes(setup: &Value) -> Vec<&'static str> {
    let mode_config = setup["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|option| option["category"] == "mode" && option["type"] == "select");
    let pairs = |modes: Vec<&Value>, id: &str| -> Vec<(String, String)> {
        modes
            .into_iter()
            .map(|mode| {
                (
                    mode[id].as_str().unwrap_or("").trim().to_owned(),
                    mode["name"].as_str().unwrap_or("").trim().to_owned(),
                )
            })
            .collect()
    };
    let (current, available) = if !setup["modes"].is_null() {
        (
            setup["modes"]["currentModeId"].as_str(),
            pairs(
                setup["modes"]["availableModes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .collect(),
                "id",
            ),
        )
    } else if let Some(config) = mode_config {
        (
            config["currentValue"].as_str(),
            pairs(flatten_choices(config), "value"),
        )
    } else {
        (None, Vec::new())
    };
    let offers_auto = current.is_some_and(|c| !c.trim().is_empty())
        && available
            .iter()
            .any(|(id, name)| id == "auto" && !name.is_empty());
    if offers_auto {
        RUNTIME_MODES_WITH_AUTO.to_vec()
    } else {
        RUNTIME_MODES_WITHOUT_AUTO.to_vec()
    }
}

/// `applyModelCatalog` with the manifest's Antigravity catalog: legacy flags, and the catalog's
/// default chat model as the default, which takes the previous default's aliases.
fn apply_catalog(models: &mut [Value]) {
    let manifest: Value =
        serde_json::from_str(crate::provider_jobs::MODEL_MANIFEST).unwrap_or(Value::Null);
    let catalog = &manifest["providers"]["antigravity"];
    let entries = catalog["models"].as_array().cloned().unwrap_or_default();
    for model in models.iter_mut() {
        if model["isCustom"] == true {
            continue;
        }
        let legacy = entries
            .iter()
            .find(|entry| entry["slug"] == model["slug"])
            .is_some_and(|entry| entry["status"] == "legacy");
        if legacy {
            model["isLegacy"] = json!(true);
        } else if let Some(object) = model.as_object_mut() {
            object.shift_remove("isLegacy");
        }
    }
    let Some(requested) = catalog["defaults"]["chat"].as_str() else {
        return;
    };
    if !models.iter().any(|model| model["slug"] == requested) {
        return;
    }
    let Some(previous) = models
        .iter()
        .position(|model| model["isDefault"] == true && model["slug"] != requested)
    else {
        return;
    };
    let moved = models[previous]["aliases"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(object) = models[previous].as_object_mut() {
        object.shift_remove("isDefault");
        object.shift_remove("aliases");
    }
    if let Some(model) = models.iter_mut().find(|model| model["slug"] == requested) {
        let mut aliases = model["aliases"].as_array().cloned().unwrap_or_default();
        for alias in moved {
            if !aliases.contains(&alias) {
                aliases.push(alias);
            }
        }
        model["isDefault"] = json!(true);
        if !aliases.is_empty() {
            model["aliases"] = Value::Array(aliases);
        }
    }
}

// ---------------------------------------------------------------------------
// Status

/// What the health probe found: the runtime's version (when known without starting it), or why
/// it cannot run and whether the install is missing.
#[derive(Clone)]
pub(crate) struct Status {
    probe: Option<Result<Option<String>, (String, bool)>>,
}

impl Status {
    /// The snapshot before a probe (`initialDraft`).
    pub(crate) fn pending() -> Self {
        Self { probe: None }
    }

    /// The driver's `probe` with `checkAntigravityProvider`'s reading of it.
    pub(crate) fn probe(dir: &Path, config: &Value, environment: &[(String, String)]) -> Self {
        let auth = Auth::of(config);
        let result = match auth.config_issue() {
            Some(issue) => Err((issue.to_owned(), false)),
            None => {
                let base = dir.parent().unwrap_or(dir);
                resolve_executable(base, config["binaryPath"].as_str().unwrap_or(""), environment)
                    .and_then(|executable| match &executable.version {
                        Some(version) => match runtime_refusal(version, &executable) {
                            Some(refusal) => Err(refusal),
                            None => Ok(executable.version),
                        },
                        None => Ok(None),
                    })
                    .map_err(|detail| {
                        static MISSING: LazyLock<regex::Regex> = LazyLock::new(|| {
                            regex::Regex::new(
                                r"(?i)not installed|missing|incomplete|changed on disk|does not publish",
                            )
                            .unwrap()
                        });
                        let missing = MISSING.is_match(&detail);
                        (detail, missing)
                    })
            }
        };
        Self {
            probe: Some(result),
        }
    }

    /// The fields of the catalog entry, models and slash commands included: the probe applied to
    /// what sessions reported, as `applyCheck` updates the provider's draft.
    pub(crate) fn fields(
        &self,
        dir: &Path,
        instance: &str,
        config: &Value,
        enabled: bool,
        checked_at: &str,
    ) -> Value {
        let auth = Auth::of(config);
        let session = SESSIONS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&(dir.to_owned(), instance.to_owned()))
            .filter(|session| session.fingerprint == *config)
            .cloned();
        let modes: Vec<String> = match &session {
            Some(session) if !session.runtime_modes.is_empty() => session
                .runtime_modes
                .iter()
                .map(|mode| (*mode).to_owned())
                .collect(),
            _ => remembered_modes(dir, instance, &auth.method).unwrap_or_else(|| {
                RUNTIME_MODES_WITHOUT_AUTO
                    .iter()
                    .map(|mode| (*mode).to_owned())
                    .collect()
            }),
        };
        let mut fields = json!({
            "installed":false,"version":null,"status":"warning",
            "auth":{"status":"unknown","type":auth.method},"checkedAt":checked_at,
            "models":[],"slashCommands":[],"skills":[],
            "showInteractionModeToggle":false,"supportedRuntimeModes":modes,
            "supportsConversationRollback":true,
            // Not ported: Antigravity's text generation.
            "supportsTextGeneration":false,
            "workspaceSnapshots":[],
        });
        if !enabled {
            fields["status"] = "disabled".into();
            fields["message"] = "Antigravity is disabled in Appz Studio settings.".into();
            return fields;
        }
        let Some(probe) = &self.probe else {
            fields["message"] = "Checking Antigravity availability.".into();
            return fields;
        };
        let (sign_in, unchecked) = if auth.uses_credentials() {
            (
                format!(
                    "Connect with {} to use Antigravity and load models.",
                    auth.label()
                ),
                format!(
                    "Antigravity is installed. Connect with {} to load models.",
                    auth.label()
                ),
            )
        } else {
            (
                SIGN_IN_MESSAGE.to_owned(),
                AUTH_UNCHECKED_MESSAGE.to_owned(),
            )
        };
        let account = session
            .as_ref()
            .filter(|session| session.signed_in || session.signed_out);
        match account {
            Some(session) if session.signed_in => {
                fields["auth"] =
                    json!({"status":"authenticated","type":auth.method,"label":auth.label()});
            }
            Some(_) => {
                fields["auth"] = if auth.uses_credentials() {
                    json!({"status":"unauthenticated","type":auth.method,"label":auth.label()})
                } else {
                    json!({"status":"unauthenticated"})
                };
            }
            None => {}
        }
        let authenticated = account.is_some_and(|session| session.signed_in);
        let session_version = session.as_ref().and_then(|session| session.version.clone());
        let (missing, error, version) = match probe {
            Err((detail, missing)) => {
                let detail = detail.trim();
                let message = if detail.is_empty() {
                    "Antigravity could not complete its local health check.".to_owned()
                } else {
                    detail.to_owned()
                };
                (*missing, Some(message), session_version)
            }
            // A runtime found on PATH has no version until a session's `initialize` names it.
            Ok(version) => (false, None, version.clone().or(session_version)),
        };
        fields["installed"] = (!missing).into();
        fields["version"] = version.into();
        fields["status"] = match (&error, authenticated) {
            (Some(_), _) => "error",
            (None, true) => "ready",
            (None, false) => "warning",
        }
        .into();
        let message = error.or_else(|| {
            (!authenticated).then(|| {
                if account.is_some() {
                    sign_in.clone()
                } else {
                    unchecked.clone()
                }
            })
        });
        if let Some(message) = message {
            fields["message"] = message.into();
        }
        if let Some(session) = account.filter(|session| session.signed_in && !missing) {
            let mut models = session.models.clone();
            apply_catalog(&mut models);
            fields["models"] = models.into();
            fields["slashCommands"] = session.slash_commands.clone().into();
            fields["workspaceSnapshots"] = session
                .workspaces
                .iter()
                .map(|(cwd, commands)| {
                    json!({"cwd":cwd,"checkedAt":checked_at,"slashCommands":commands,"skills":[]})
                })
                .collect();
        }
        fields
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_config_issues_like_the_reference() {
        let auth = Auth::of(&json!({"authMethod":"agent-platform","gcpProject":"p"}));
        assert!(
            auth.config_issue()
                .unwrap()
                .starts_with("Agent Platform needs")
        );
        assert!(
            Auth::of(&json!({"authMethod":"agent-platform","apiKey":"k"}))
                .config_issue()
                .is_none()
        );
        assert!(
            Auth::of(&json!({"authMethod":"oauth-business"}))
                .config_issue()
                .is_some()
        );
        let personal = Auth::of(&json!({}));
        assert_eq!(
            (personal.method.as_str(), personal.config_issue()),
            ("oauth-personal", None)
        );
    }

    #[test]
    fn runtimes_before_open_model_access_or_rated_broken_are_refused() {
        let external = Executable {
            path: PathBuf::from("/opt/agy"),
            version: None,
            managed: false,
        };
        let managed = Executable {
            managed: true,
            ..external.clone()
        };
        assert!(runtime_refusal("1.5.22", &managed).is_none());
        assert!(runtime_refusal("unknown", &managed).is_none());
        // The manifest rates anything before 1.5.0 broken for this release.
        assert_eq!(
            runtime_refusal("agy_acp_server_1.4.5", &managed).unwrap(),
            "Antigravity agy_acp_server_1.4.5 does not work with this Appz Studio release. Update it in Antigravity setup to >=1.5.22 <2, then retry."
        );
        let refusal = runtime_refusal("1.5.0", &external).unwrap();
        assert!(
            refusal.starts_with("Antigravity 1.5.0 only serves allowlisted editors, not Appz Studio. Update the Antigravity executable at ")
                && refusal.ends_with(" to 1.5.1 or newer, then retry."),
            "{refusal}"
        );
    }

    #[test]
    fn the_profile_is_hashed_per_instance() {
        let profile = profile_directory(Path::new("state"), "antigravity");
        assert_eq!(
            profile.parent().unwrap(),
            Path::new("state").join("providers").join("antigravity")
        );
        assert_eq!(profile.file_name().unwrap().len(), 64);
        assert_ne!(
            profile,
            profile_directory(Path::new("state"), "Antigravity")
        );
    }

    #[test]
    fn a_custom_executable_must_be_the_agy_cli() {
        let dir = tempfile::tempdir().unwrap();
        let named = |name: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            path
        };
        let agy = named(if cfg!(windows) { "agy.exe" } else { "agy" });
        let other = named(if cfg!(windows) { "other.exe" } else { "other" });
        let found = resolve_executable(dir.path(), &agy.display().to_string(), &[]).unwrap();
        assert_eq!(
            (found.path, found.version, found.managed),
            (agy.clone(), None, false)
        );
        let path = env::join_paths([dir.path()]).unwrap().into_string().unwrap();
        for binary in ["", "agy"] {
            let found = resolve_executable(dir.path(), binary, &[("PATH".into(), path.clone())]).unwrap();
            assert_eq!(found.path, agy);
        }
        assert!(
            resolve_executable(dir.path(), &other.display().to_string(), &[])
                .unwrap_err()
                .starts_with("The custom Antigravity executable is missing")
        );
    }

    #[test]
    fn the_managed_install_names_its_version() {
        let base = tempfile::tempdir().unwrap();
        let (platform, arch) = target();
        let managed = base
            .path()
            .join("tools")
            .join("antigravity-acp")
            .join(format!("{platform}-{arch}"));
        let release = "a".repeat(64);
        let directory = managed.join("versions").join(&release);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join(cli_name()), b"bin").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                directory.join(cli_name()),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let record = |version: &str| {
            json!({"releaseId":release,"version":version,"executable":{"name":cli_name(),"bytes":3}}).to_string()
        };
        std::fs::write(directory.join(".install-complete.json"), record("1.5.22")).unwrap();
        std::fs::write(
            managed.join("active.json"),
            json!({"releaseId":release}).to_string(),
        )
        .unwrap();
        let found = resolve_executable(base.path(), "", &[]).unwrap();
        assert_eq!(
            (found.version.as_deref(), found.managed),
            (Some("1.5.22"), true)
        );
        // A release this Appz Studio no longer runs is withdrawn.
        std::fs::write(directory.join(".install-complete.json"), record("1.4.5")).unwrap();
        assert_eq!(
            resolve_executable(base.path(), "", &[]).unwrap_err(),
            "Antigravity 1.4.5 no longer works with this Appz Studio release. Update it in Antigravity setup."
        );
    }

    fn model_option(current: &str, options: Value) -> Value {
        json!({"id":"model","name":"Model","category":"model","type":"select",
            "currentValue":current,"options":options})
    }

    #[test]
    fn session_models_list_each_choice_once_with_the_default_and_its_thinking_levels() {
        let thinking = |current: &str| {
            json!({"id":"thinking_level","name":"Thinking Level","category":"thought_level",
                "type":"select","currentValue":current,
                "options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]})
        };
        let setup = json!({"configOptions":[model_option("gemini", json!([
            {"group":"A","name":"A","options":[{"value":"gemini","name":"Gemini"},{"value":"g2","name":"Gemini"}]},
            {"value":"claude","name":"Claude"},{"value":"plain","name":"Plain"},{"value":"gemini","name":"Again"}])),
            thinking("high")]});
        let mut levels = ThinkingLevels::new();
        levels.insert("claude".into(), Some(thinking("low")));
        levels.insert("plain".into(), None);
        let models = build_models(&setup, &levels, None, true);
        let slugs: Vec<_> = models.iter().map(|m| m["slug"].as_str().unwrap()).collect();
        assert_eq!(slugs, ["gemini", "g2", "claude", "plain"]);
        assert_eq!(models[1]["name"], "Gemini (g2)");
        assert_eq!(models[0]["isDefault"], true);
        assert_eq!(models[0]["aliases"], json!([DEFAULT_MODEL_ALIAS]));
        let level = |i: usize| models[i]["capabilities"]["optionDescriptors"][0].clone();
        assert_eq!(
            (level(0)["currentValue"].clone(), level(0)["role"].clone()),
            (json!("high"), json!("reasoning"))
        );
        assert_eq!(level(2)["currentValue"], "low");
        assert!(level(1).is_null() && level(3).is_null());
        // Without a model option, the legacy model list counts.
        let legacy =
            json!({"models":{"currentModelId":"a","availableModels":[{"modelId":"a","name":"A"}]}});
        assert_eq!(build_models(&legacy, &levels, None, true)[0]["slug"], "a");
    }

    #[test]
    fn auto_is_offered_only_where_the_session_lists_it() {
        let modes = |ids: &[&str]| {
            json!({"modes":{"currentModeId":"default",
                "availableModes":ids.iter().map(|id| json!({"id":id,"name":id})).collect::<Vec<_>>()}})
        };
        assert_eq!(
            runtime_modes(&modes(&["default", "auto"])),
            RUNTIME_MODES_WITH_AUTO
        );
        assert_eq!(
            runtime_modes(&modes(&["default"])),
            RUNTIME_MODES_WITHOUT_AUTO
        );
        assert_eq!(runtime_modes(&json!({})), RUNTIME_MODES_WITHOUT_AUTO);
    }

    #[test]
    fn the_snapshot_follows_the_probe_and_what_sessions_reported() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().join("userdata");
        let config = json!({"binaryPath":"/no/such/agy"});
        let fields =
            |status: &Status, enabled: bool| status.fields(&dir, "ag", &config, enabled, "now");
        let pending = fields(&Status::pending(), true);
        assert_eq!(
            (
                pending["status"].clone(),
                pending["message"].clone(),
                pending["installed"].clone()
            ),
            (
                json!("warning"),
                json!("Checking Antigravity availability."),
                json!(false)
            )
        );
        assert_eq!(
            pending["auth"],
            json!({"status":"unknown","type":"oauth-personal"})
        );
        assert_eq!(
            pending["supportedRuntimeModes"],
            json!(RUNTIME_MODES_WITHOUT_AUTO)
        );
        assert_eq!(fields(&Status::pending(), false)["status"], "disabled");
        // A missing custom executable is an error, and not installed (`isMissingInstallation`).
        let missing = fields(&Status::probe(&dir, &config, &[]), true);
        assert_eq!(
            (missing["status"].clone(), missing["installed"].clone()),
            (json!("error"), json!(false))
        );
        assert!(
            missing["message"]
                .as_str()
                .unwrap()
                .starts_with("The custom Antigravity executable is missing")
        );
        // Installed but no session yet: unchecked.
        let ok = Status {
            probe: Some(Ok(Some("1.5.22".into()))),
        };
        let unchecked = fields(&ok, true);
        assert_eq!(
            (
                unchecked["status"].clone(),
                unchecked["version"].clone(),
                unchecked["message"].clone()
            ),
            (
                json!("warning"),
                json!("1.5.22"),
                json!(AUTH_UNCHECKED_MESSAGE)
            )
        );
        // A session signs the account in and lists its models, modes and commands.
        let setup = json!({"configOptions":[model_option("m", json!([{"value":"m","name":"M"}]))],
            "modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"auto","name":"Auto"}]}});
        session_started(
            &dir,
            "ag",
            &config,
            &json!({"agentInfo":{"version":"1.5.30"}}),
            &setup,
            "/w",
            false,
        );
        session_update(
            &dir,
            "ag",
            &config,
            &json!({"sessionUpdate":"available_commands_update",
            "availableCommands":[{"name":"goal","description":" Set a goal ","input":{"hint":"text"}},{"name":"goal","description":"dup"}]}),
            "/w",
        );
        let ready = fields(&ok, true);
        assert_eq!(ready["status"], "ready");
        assert!(ready.get("message").is_none());
        assert_eq!(
            ready["auth"],
            json!({"status":"authenticated","type":"oauth-personal","label":"Google account"})
        );
        assert_eq!(ready["models"][0]["slug"], "m");
        assert_eq!(
            ready["supportedRuntimeModes"],
            json!(RUNTIME_MODES_WITH_AUTO)
        );
        assert_eq!(
            ready["slashCommands"],
            json!([{"name":"goal","description":"Set a goal","input":{"hint":"text"}}])
        );
        assert_eq!(ready["workspaceSnapshots"][0]["cwd"], "/w");
        // The modes outlive the server, for this sign-in method only.
        assert_eq!(
            remembered_modes(&dir, "ag", "oauth-personal").unwrap(),
            RUNTIME_MODES_WITH_AUTO
        );
        assert!(remembered_modes(&dir, "ag", "gemini-api-key").is_none());
        // A sign-in request signs it out.
        sign_in_required(&dir, "ag", &config);
        let signed_out = fields(&ok, true);
        assert_eq!(
            (
                signed_out["status"].clone(),
                signed_out["message"].clone(),
                signed_out["auth"].clone()
            ),
            (
                json!("warning"),
                json!(SIGN_IN_MESSAGE),
                json!({"status":"unauthenticated"})
            )
        );
        assert_eq!(signed_out["models"], json!([]));
        assert_eq!(
            signed_out["supportedRuntimeModes"],
            json!(RUNTIME_MODES_WITHOUT_AUTO)
        );
        // Other settings are another provider: what sessions reported is gone.
        let other = json!({"binaryPath":"/no/such/agy","authMethod":"oauth-business","gcpProject":"p","gcpLocation":"l"});
        assert_eq!(
            ok.fields(&dir, "ag", &other, true, "now")["message"],
            AUTH_UNCHECKED_MESSAGE
        );
    }

    #[test]
    fn the_catalog_default_takes_the_session_defaults_aliases() {
        let mut models = vec![
            json!({"slug":"gemini-4-carbon","isDefault":true,"aliases":[DEFAULT_MODEL_ALIAS],"isCustom":false}),
            json!({"slug":"gemini-3.8-flash-high","isCustom":false}),
        ];
        apply_catalog(&mut models);
        assert!(models[0].get("isDefault").is_none());
        assert_eq!(models[1]["isDefault"], true);
        assert_eq!(models[1]["aliases"], json!([DEFAULT_MODEL_ALIAS]));
    }
}
