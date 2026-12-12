//! The status of a Claude instance: a port of `makePendingClaudeProvider`,
//! `checkClaudeProviderStatus` and `probeClaudeCapabilities`
//! (apps/server/src/provider/ClaudeProvider.ts).
//!
//! Node asks Claude through the Claude Agent SDK, which starts the CLI in streaming mode and
//! sends it one `initialize` control request; with no prompt, nothing reaches the API. Rust sends
//! the same request to the same arguments.
//!
//! Not ported: the models a Claude gateway reports
//! (`claudeReportedModels` and `modelsIncomplete`), the effort caps of Claude's settings,
//! workspace snapshots and skills, the wait for gateway model discovery, and the install
//! channel's version advisory. The SDK's own `CLAUDE_AGENT_SDK_VERSION` and
//! `CLAUDE_CODE_SDK_*` variables are not set.
use super::{probe_timeout, semver::semver};
use crate::{
    provider_jobs::{ClaudeModel, claude_catalog},
    provider_run::{self, Tree},
    serve::parse_lenient_json,
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        LazyLock,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

/// `CAPABILITIES_PROBE_TIMEOUT_MS` and `CLAUDE_VERSION_CHECK_TIMEOUT_MS`.
const CAPABILITIES_TIMEOUT_MS: u64 = 25_000;
const VERSION_TIMEOUT_MS: u64 = 20_000;
const OUTPUT_LIMIT: u64 = 8 * 1024 * 1024;
const INITIALIZE_ID: &str = "t3-status-initialize";

/// The variables of a Claude Code session that launched this server (`mergeClaudeProcessEnvironment`).
const HOST_SESSION_VARIABLES: [&str; 12] = [
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
];

/// How `claude --version` ended.
pub(super) enum Version {
    /// There is no such program.
    Missing,
    Failed,
    TimedOut,
    Ran {
        success: bool,
        /// Standard output, a newline, then standard error.
        output: String,
    },
}

/// How asking an installed Claude who is signed in failed.
pub(super) enum Failure {
    TimedOut,
    Other,
}

/// What Claude's `initialize` response says: the `account` and the slash commands.
#[derive(Default)]
pub(super) struct Capabilities {
    email: Option<String>,
    subscription_type: Option<String>,
    token_source: Option<String>,
    api_key_source: Option<String>,
    api_provider: Option<String>,
    slash_commands: Vec<Value>,
}

/// What a status depends on besides the two probes.
pub(super) struct Context {
    /// `ANTHROPIC_BASE_URL` of Claude's settings, else of the environment.
    base_url: Option<String>,
    /// `CLAUDE_CONFIG_DIR` as the environment gives it.
    config_dir: Option<String>,
    /// The absolute directory the probes run in.
    cwd: String,
    timeout: Duration,
}

/// The provider fields a probe decides: Node's `ProviderProbeResult` without usage limits, and
/// the slash commands of an instance that got as far as its version.
#[derive(Clone)]
pub(crate) struct Status {
    installed: bool,
    version: Option<String>,
    state: &'static str,
    auth: Value,
    message: Option<String>,
    /// Set once the version check passed: that version decides the models, with these commands.
    commands: Option<Vec<Value>>,
}

impl Status {
    fn new(installed: bool, state: &'static str, message: impl Into<String>) -> Self {
        Self {
            installed,
            version: None,
            state,
            auth: json!({"status":"unknown"}),
            message: Some(message.into()),
            commands: None,
        }
    }

    /// `makePendingClaudeProvider`: what an instance reports until a probe has answered.
    pub(crate) fn pending(enabled: bool) -> Self {
        Self::new(
            false,
            "warning",
            if enabled {
                "Claude provider status has not been checked in this session yet."
            } else {
                "Claude is disabled in Appz Studio settings."
            },
        )
    }

    /// The fields of a catalog entry; Node's `buildServerProvider` reports a disabled instance
    /// as `disabled` whatever the probe said.
    pub(crate) fn fields(&self, enabled: bool, checked_at: &str) -> Value {
        let mut fields = json!({
            "installed":self.installed,"version":self.version,
            "status":if enabled { self.state } else { "disabled" },
            "auth":self.auth,"checkedAt":checked_at,
        });
        if let Some(message) = &self.message {
            fields["message"] = message.as_str().into();
        }
        // No gateway models are read, so a ready list is always incomplete: the registry then
        // keeps the models it had (`mergeProviderModels`).
        if enabled && self.state == "ready" {
            fields["modelsIncomplete"] = true.into();
        }
        fields
    }

    /// The version that decides the models, and the slash commands, of a probe that got past the
    /// version check; `None` when the entry keeps its pending lists.
    pub(crate) fn listing(&self) -> Option<(Option<&str>, Value)> {
        let commands = self.commands.as_ref()?;
        Some((self.version.as_deref(), json!(commands)))
    }

    /// `resolveClaudeUpdateRequiredModels`: the current models this version cannot run.
    pub(crate) fn update_required(&self, catalog: &[ClaudeModel]) -> Vec<Value> {
        let Some(version) = self.version.as_deref().and_then(semver) else {
            return Vec::new();
        };
        catalog
            .iter()
            .filter_map(|entry| {
                let min = entry.min_version.as_deref()?;
                if entry.model["isLegacy"] == true || version >= semver(min)? {
                    return None;
                }
                let mut model = json!({"slug":entry.model["slug"],"name":entry.model["name"]});
                if let Some(badge) = entry.model["badge"].as_str() {
                    model["badge"] = badge.into();
                }
                model["minVersion"] = min.into();
                Some(model)
            })
            .collect()
    }
}

/// `COMPACT_SLASH_COMMAND`.
fn compact() -> Value {
    json!({"name":"compact","description":"Summarize the conversation and reduce context usage"})
}

/// `mergeProviderModels` of the provider registry for a Claude entry, where the registry keeps
/// the models it had (`previous`) because the probe lists no gateway models: a model the probe
/// lists takes the capabilities, and the default, `previous` gave it, and every other built-in
/// model of `previous` stays after them unless an upgrade would unlock it.
pub(crate) fn merge_models(
    previous: &Value,
    next: Vec<Value>,
    update_required: &[Value],
) -> Vec<Value> {
    let previous = previous.as_array().map_or(&[][..], Vec::as_slice);
    let has_capabilities = |model: &Value| {
        model["capabilities"]["optionDescriptors"]
            .as_array()
            .is_some_and(|descriptors| !descriptors.is_empty())
    };
    let retainable: Vec<&Value> = previous
        .iter()
        .filter(|model| {
            model["isCustom"] != true
                && !update_required
                    .iter()
                    .any(|required| required["slug"] == model["slug"])
        })
        .collect();
    if next.is_empty() && !retainable.is_empty() {
        return retainable.into_iter().cloned().collect();
    }
    let preserve_default = !next.is_empty() && !next.iter().any(|model| model["isDefault"] == true);
    let next_slugs: Vec<Value> = next.iter().map(|model| model["slug"].clone()).collect();
    let mut merged: Vec<Value> = next
        .into_iter()
        .map(|mut model| {
            let Some(old) = previous.iter().find(|old| old["slug"] == model["slug"]) else {
                return model;
            };
            if !has_capabilities(&model) && has_capabilities(old) {
                model["capabilities"] = old["capabilities"].clone();
            }
            if preserve_default && old["isDefault"] == true {
                model["isDefault"] = true.into();
                let mut aliases: Vec<Value> = Vec::new();
                for alias in [&model["aliases"], &old["aliases"]]
                    .into_iter()
                    .filter_map(|aliases| aliases.as_array())
                    .flatten()
                {
                    if !aliases.contains(alias) {
                        aliases.push(alias.clone());
                    }
                }
                if !aliases.is_empty() {
                    model["aliases"] = aliases.into();
                }
            }
            model
        })
        .collect();
    merged.extend(
        retainable
            .into_iter()
            .filter(|model| !next_slugs.contains(&model["slug"]))
            .cloned(),
    );
    merged
}

/// `isVersionSupported` of `resolveClaudeModelsForVersion`.
pub(crate) fn supports(entry: &ClaudeModel, version: Option<&str>) -> bool {
    if entry.min_version.is_none() && entry.max_version_exclusive.is_none() {
        return true;
    }
    let Some(version) = version.and_then(semver) else {
        return false;
    };
    if entry
        .min_version
        .as_deref()
        .and_then(semver)
        .is_some_and(|min| version < min)
    {
        return false;
    }
    !entry
        .max_version_exclusive
        .as_deref()
        .and_then(semver)
        .is_some_and(|max| version >= max)
}

/// `formatClaudeVersionUpgradeMessage` without an install channel: the oldest model the version
/// cannot run names the upgrade.
fn upgrade_message(catalog: &[ClaudeModel], version: Option<&str>) -> Option<String> {
    let parsed = version.and_then(semver);
    let unavailable = catalog
        .iter()
        .filter_map(|entry| {
            let min = entry.min_version.as_deref()?;
            let min_parsed = semver(min)?;
            (version.is_none() || parsed.as_ref().is_some_and(|v| *v < min_parsed))
                .then_some((entry, min, min_parsed))
        })
        .min_by(|(_, _, left), (_, _, right)| left.cmp(right))?;
    let (entry, min, _) = unavailable;
    let label = version.map_or_else(|| "the installed version".into(), |v| format!("v{v}"));
    Some(format!(
        "Claude Code {label} is too old for {}. Upgrade to v{min} or newer to access it.",
        entry.model["name"].as_str().unwrap_or_default()
    ))
}

/// `checkClaudeProviderStatus` after the version check: `capabilities` asks Claude who is signed
/// in, and runs only for a version that ran.
pub(super) fn status(
    catalog: &[ClaudeModel],
    version: Version,
    capabilities: impl FnOnce() -> Result<Capabilities, Failure>,
    context: &Context,
) -> Status {
    let output = match version {
        Version::Missing => {
            return Status::new(
                false,
                "error",
                "Claude Agent CLI (`claude`) was not found on PATH.",
            );
        }
        Version::Failed => {
            return Status::new(
                true,
                "error",
                "Failed to execute Claude Agent CLI health check.",
            );
        }
        Version::TimedOut => {
            return Status::new(
                true,
                "error",
                "Claude Agent CLI is installed but failed to run. Timed out while running command.",
            );
        }
        // A failed run reports no version: its output can be a wrapper's.
        Version::Ran { success: false, .. } => {
            return Status::new(
                true,
                "error",
                "Claude Agent CLI is installed but failed to run.",
            );
        }
        Version::Ran { output, .. } => output,
    };
    let version = cli_version(&output);
    let installed = |state, message: Option<String>, auth, commands| Status {
        installed: true,
        version: version.clone(),
        state,
        auth,
        message,
        commands: Some(commands),
    };
    let unknown = || json!({"status":"unknown"});
    let capabilities = match capabilities() {
        Ok(capabilities) => capabilities,
        Err(failure) => {
            return installed(
                "warning",
                Some(match failure {
                    Failure::TimedOut => format!(
                        "Timed out after {}s while checking Claude account status.",
                        context.timeout.as_millis() as f64 / 1_000.0
                    ),
                    Failure::Other => {
                        "Claude Agent CLI failed while checking account status.".into()
                    }
                }),
                unknown(),
                dedupe(vec![compact()]),
            );
        }
    };
    let commands = dedupe([vec![compact()], capabilities.slash_commands.clone()].concat());
    // First-party account fields cannot verify custom endpoint credentials.
    let endpoint = custom_endpoint(context.base_url.as_deref());
    if endpoint.is_none() && capabilities.auth_status() == "unauthenticated" {
        return installed(
            "error",
            Some(match &context.config_dir {
                None => "Claude Code is not authenticated. Run `claude auth login` and try again."
                    .to_owned(),
                Some(config_dir) => signed_out_message(config_dir, &context.cwd),
            }),
            json!({"status":"unauthenticated"}),
            commands,
        );
    }
    // A proxy's ANTHROPIC_AUTH_TOKEN reads as an API key; the endpoint is what the token is for.
    let metadata = capabilities
        .api_provider_metadata()
        .or_else(|| {
            endpoint.as_ref().map(|url| {
                json!({"type":"customEndpoint","label":"Custom API endpoint",
                    "endpoint":url.origin().ascii_serialization()})
            })
        })
        .or_else(|| capabilities.metadata());
    let mut auth = json!({"status":"authenticated"});
    if let Some(email) = capabilities
        .email
        .as_deref()
        .filter(|email| !email.is_empty())
    {
        auth["email"] = email.into();
    }
    if let (Some(metadata), Some(auth)) = (metadata, auth.as_object_mut()) {
        auth.extend(metadata.as_object().cloned().unwrap_or_default());
    }
    installed(
        "ready",
        upgrade_message(catalog, version.as_deref()),
        auth,
        commands,
    )
}

impl Capabilities {
    fn from_response(response: &Value) -> Self {
        let account = &response["account"];
        let text = |key: &str| account[key].as_str().map(str::to_owned);
        Self {
            email: text("email"),
            subscription_type: text("subscriptionType"),
            token_source: text("tokenSource"),
            api_key_source: text("apiKeySource"),
            api_provider: text("apiProvider"),
            slash_commands: dedupe(parse_commands(&response["commands"])),
        }
    }

    /// `hasApiKey`.
    fn has_api_key(&self) -> bool {
        self.api_key_source
            .as_deref()
            .is_some_and(|source| !source.is_empty() && source != "none")
    }

    /// `claudeAuthStatus`: probe completion only proves Claude started, and only
    /// `tokenSource: "none"` disproves auth.
    fn auth_status(&self) -> &'static str {
        if self
            .api_provider
            .as_deref()
            .is_some_and(|p| p != "firstParty")
            || self.token_source.as_deref() != Some("none")
            || self.has_api_key()
            || self.email.as_deref().is_some_and(|e| !e.is_empty())
            || self
                .subscription_type
                .as_deref()
                .is_some_and(|s| !s.is_empty())
        {
            "authenticated"
        } else {
            "unauthenticated"
        }
    }

    /// `apiProviderAuthMetadata`.
    fn api_provider_metadata(&self) -> Option<Value> {
        (self.api_provider.as_deref() == Some("bedrock"))
            .then(|| json!({"type":"bedrock","label":"Amazon Bedrock"}))
    }

    /// `claudeAuthMetadata`.
    fn metadata(&self) -> Option<Value> {
        let key_method = self.token_source.as_deref().is_some_and(|method| {
            matches!(
                squash(method).as_str(),
                "apikey" | "anthropicapikey" | "anthropicauthtoken"
            )
        });
        if key_method || self.has_api_key() {
            return Some(json!({"type":"apiKey","label":"Claude API Key"}));
        }
        let subscription = self
            .subscription_type
            .as_deref()
            .filter(|s| !s.is_empty())?;
        Some(json!({"type":subscription,"label":subscription_auth_label(subscription)}))
    }
}

/// `value.toLowerCase().replace(/[\s_-]+/g, "")`.
fn squash(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '_' | '-'))
        .collect()
}

/// `toTitleCaseWords`.
fn title_case(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || matches!(c, '_' | '-'))
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            let first: String = chars
                .next()
                .into_iter()
                .flat_map(char::to_uppercase)
                .collect();
            first + &chars.as_str().to_lowercase()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `claudeSubscriptionLabel`.
fn subscription_label(subscription: &str) -> Option<String> {
    let normalized = squash(subscription);
    if normalized.is_empty() {
        return None;
    }
    Some(match normalized.as_str() {
        "claudemaxsubscription" | "claudemax5xsubscription" | "max" | "maxplan" | "max5" => {
            "Max".to_owned()
        }
        "claudemax20xsubscription" | "max20" => "Ultra".to_owned(),
        "claudeenterprisesubscription" | "enterprise" => "Enterprise".to_owned(),
        "claudeteamsubscription" | "team" => "Team".to_owned(),
        "claudeprosubscription" | "pro" => "Pro".to_owned(),
        "claudefreesubscription" | "free" => "Free".to_owned(),
        _ => title_case(subscription),
    })
}

/// `formatClaudeSubscriptionAuthLabel`.
fn subscription_auth_label(subscription: &str) -> String {
    let label = subscription_label(subscription).unwrap_or_else(|| title_case(subscription));
    let normalized = squash(&label);
    match (
        normalized.starts_with("claude"),
        normalized.ends_with("subscription"),
    ) {
        (true, true) => label,
        (true, false) => format!("{label} Subscription"),
        (false, true) => format!("Claude {label}"),
        (false, false) => format!("Claude {label} Subscription"),
    }
}

/// `customClaudeApiEndpointHost`: an `ANTHROPIC_BASE_URL` that is not Anthropic's own API.
fn custom_endpoint(base_url: Option<&str>) -> Option<url::Url> {
    let url = url::Url::parse(base_url?.trim()).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url
            .host_str()
            .is_some_and(|host| !host.is_empty() && host != "api.anthropic.com"))
    .then_some(url)
}

/// `claudeSignedOutMessage` for a configured Claude home.
fn signed_out_message(config_dir: &str, cwd: &str) -> String {
    let quote = |text: &str| serde_json::to_string(text).unwrap_or_default();
    format!(
        "Claude could not authenticate. For subscription login, run `claude auth login` on this environment's machine from {}, with CLAUDE_CONFIG_DIR set to {}, then start a new thread. For API-key authentication, check this instance's configured credentials.",
        quote(cwd),
        quote(config_dir)
    )
}

/// `parseClaudeInitializationCommands`.
fn parse_commands(commands: &Value) -> Vec<Value> {
    let text = |value: &Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    commands
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|command| {
            let mut parsed = json!({"name":text(&command["name"])?});
            if let Some(description) = text(&command["description"]) {
                parsed["description"] = description.into();
            }
            if let Some(hint) = text(&command["argumentHint"]) {
                parsed["input"] = json!({"hint":hint});
            }
            Some(parsed)
        })
        .collect()
}

/// `dedupeSlashCommands`: names match in any case, and a repeat only fills in what the first
/// lacks.
fn dedupe(commands: Vec<Value>) -> Vec<Value> {
    let mut deduped: Vec<(String, Value)> = Vec::new();
    for command in commands {
        let Some(name) = command["name"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            continue;
        };
        let key = name.to_lowercase();
        match deduped.iter_mut().find(|(known, _)| *known == key) {
            None => {
                let mut command = command.clone();
                command["name"] = name.into();
                deduped.push((key, command));
            }
            Some((_, existing)) => {
                if existing["description"].as_str().is_none_or(str::is_empty)
                    && let Some(description) =
                        command["description"].as_str().filter(|d| !d.is_empty())
                {
                    existing["description"] = description.into();
                }
                if existing["input"]["hint"].as_str().is_none_or(str::is_empty)
                    && let Some(hint) = command["input"]["hint"].as_str().filter(|h| !h.is_empty())
                {
                    existing["input"] = json!({"hint":hint});
                }
            }
        }
    }
    deduped.into_iter().map(|(_, command)| command).collect()
}

/// `parseGenericCliVersion`: the first `1.2.3`, with an optional `v` before it.
pub(super) fn cli_version(output: &str) -> Option<String> {
    static VERSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?-u:\b)v?([0-9]+\.[0-9]+\.[0-9]+)(?-u:\b)").unwrap());
    VERSION.captures(output).map(|found| found[1].to_owned())
}

/// `SettingsEnv`: the `env` values Appz Studio reads from Claude's settings.
#[derive(Default)]
struct SettingsEnv {
    base_url: Option<String>,
    entrypoint: Option<String>,
}

/// `claudeSettingsPaths` without a workspace: the user's settings file, then the managed ones.
fn settings_paths(dir: &Path, environment: &[(String, String)]) -> Vec<PathBuf> {
    let variable = |name: &str| {
        super::environment_value(environment, name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    let config = match variable("CLAUDE_CONFIG_DIR") {
        Some(config) => dir.join(config),
        None => env::home_dir().unwrap_or_default().join(".claude"),
    };
    let managed = |directory: PathBuf| directory.join("managed-settings.json");
    let mut paths = vec![config.join("settings.json")];
    if cfg!(windows) {
        paths.extend(
            ["ProgramData", "ProgramFiles"]
                .into_iter()
                .filter_map(variable)
                .map(|root| managed(Path::new(&root).join("ClaudeCode"))),
        );
    } else if cfg!(target_os = "macos") {
        paths.push(managed("/Library/Application Support/ClaudeCode".into()));
    } else {
        paths.push(managed("/etc/claude-code".into()));
    }
    paths
}

/// `readClaudeSettingsEnv` over `paths`: later files win, and a file whose `env` has a text value
/// of another type is ignored whole.
fn settings_env(paths: Vec<PathBuf>) -> SettingsEnv {
    let mut found = SettingsEnv::default();
    for path in paths {
        let Ok(bytes) = fs::read(path) else { continue };
        let Some(Value::Object(root)) = parse_lenient_json(&String::from_utf8_lossy(&bytes)) else {
            continue;
        };
        let Some(Value::Object(values)) = root.get("env") else {
            continue;
        };
        let text = |name: &str| match values.get(name) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(()),
        };
        let (Ok(base_url), Ok(entrypoint), Ok(_)) = (
            text("ANTHROPIC_BASE_URL"),
            text("CLAUDE_CODE_ENTRYPOINT"),
            text("CLAUDE_CODE_PLUGIN_DIRS"),
        ) else {
            continue;
        };
        found.base_url = base_url.or(found.base_url);
        found.entrypoint = entrypoint.or(found.entrypoint);
    }
    found
}

/// The environment Node gives every Claude it starts (`mergeClaudeProcessEnvironment`), without
/// the mise downloads a status probe must not trigger (`providerProbeEnvironment`).
fn configure(command: &mut Command, entrypoint: Option<&str>) {
    for name in HOST_SESSION_VARIABLES {
        command.env_remove(name);
    }
    // The desktop runs the server as Node through Electron.
    command.env_remove("ELECTRON_RUN_AS_NODE");
    command.env("CLAUDE_CODE_ENTRYPOINT", entrypoint.unwrap_or("t3-code"));
    command.env("MISE_OFFLINE", "1");
}

/// A reader that hands over what `pipe` holds once it closes.
pub(super) fn drain(pipe: impl Read + Send + 'static) -> mpsc::Receiver<String> {
    let (send, receive) = mpsc::channel();
    // fire-and-forget: ends when the pipe closes, as the program exits or is killed.
    thread::spawn(move || {
        let mut out = Vec::new();
        let _ = pipe.take(OUTPUT_LIMIT).read_to_end(&mut out);
        let _ = send.send(String::from_utf8_lossy(&out).into_owned());
    });
    receive
}

/// `claude --version`.
fn run_version(
    binary: &Path,
    dir: &Path,
    entrypoint: Option<&str>,
    environment: &[(String, String)],
) -> Version {
    let Ok(path) = provider_run::binary(binary) else {
        return Version::Missing;
    };
    let mut command = Command::new(path);
    command
        .arg("--version")
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    provider_run::apply_environment(&mut command, environment);
    configure(&mut command, entrypoint);
    let mut tree = match Tree::new(&mut command) {
        Ok(tree) => tree,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Version::Missing,
        Err(_) => return Version::Failed,
    };
    let (Some(stdout), Some(stderr)) = (
        tree.child_mut().stdout.take(),
        tree.child_mut().stderr.take(),
    ) else {
        return Version::Failed;
    };
    let (stdout, stderr) = (drain(stdout), drain(stderr));
    let deadline = Instant::now() + probe_timeout("CLAUDE", VERSION_TIMEOUT_MS);
    loop {
        match tree.try_wait() {
            Ok(Some(status)) => {
                // The pipes close as the program exits, so one that finishes near the deadline
                // still gets a moment for the readers to hand over its output.
                let grace = deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(250));
                let read =
                    |pipe: &mpsc::Receiver<String>| pipe.recv_timeout(grace).unwrap_or_default();
                let (out, err) = (read(&stdout), read(&stderr));
                return Version::Ran {
                    success: status.success(),
                    output: format!("{out}\n{err}"),
                };
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => return Version::TimedOut,
            Err(_) => return Version::Failed,
        }
    }
}

/// `hasClaudeManagedMcpConfig`: managed-mcp.json forbids `--strict-mcp-config`.
fn has_managed_mcp_config() -> bool {
    let path = if cfg!(target_os = "macos") {
        "/Library/Application Support/ClaudeCode/managed-mcp.json"
    } else if cfg!(windows) {
        r"C:\Program Files\ClaudeCode\managed-mcp.json"
    } else {
        "/etc/claude-code/managed-mcp.json"
    };
    Path::new(path).exists()
}

/// `probeClaudeCapabilities`: starts Claude as the Agent SDK does for a probe, asks it to
/// initialize and stops it. No prompt is sent, so nothing reaches the API.
fn initialize(
    binary: &Path,
    dir: &Path,
    entrypoint: Option<&str>,
    timeout: Duration,
    environment: &[(String, String)],
) -> Result<Capabilities, Failure> {
    control_probe(
        binary,
        dir,
        entrypoint,
        None,
        environment,
        timeout,
        |request| {
            request(INITIALIZE_ID, initialize_request())
                .map(|reply| Capabilities::from_response(&reply))
        },
    )
}

fn initialize_request() -> Value {
    json!({"subtype":"initialize","systemPrompt":[""]})
}

pub(crate) struct Usage {
    pub(crate) auth: Value,
    pub(crate) response: Value,
    pub(crate) saved_oauth: bool,
    pub(crate) version: Option<String>,
}

pub(crate) fn usage_limits(
    binary: &Path,
    dir: &Path,
    home: &Path,
    active: impl Fn() -> bool,
) -> Result<Option<Usage>, ()> {
    let mut usage = control_probe(
        binary,
        dir,
        None,
        Some(home),
        &[],
        Duration::from_secs(8),
        |request| {
            if !active() {
                return Err(Failure::Other);
            }
            let reply = request(INITIALIZE_ID, initialize_request())?;
            let account = Capabilities::from_response(&reply);
            if account.auth_status() != "authenticated" {
                return Ok(None);
            }
            if !active() {
                return Err(Failure::Other);
            }
            let first_party = account
                .api_provider
                .as_deref()
                .is_none_or(|value| value == "firstParty");
            let usage = if first_party {
                request(
                    "t3-usage",
                    json!({"subtype":"get_usage","skip_behaviors":true}),
                )
                .unwrap_or(Value::Null)
            } else {
                json!({"rate_limits_available":false})
            };
            let mut auth = account
                .api_provider_metadata()
                .or_else(|| account.metadata())
                .unwrap_or_else(|| json!({"label":"Claude"}));
            auth["status"] = "authenticated".into();
            if let Some(email) = account
                .email
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                auth["email"] = email.into();
            }
            Ok(Some(Usage {
                auth,
                response: usage,
                saved_oauth: first_party
                    && account
                        .subscription_type
                        .as_deref()
                        .is_some_and(|value| !value.is_empty())
                    && account.api_key_source.as_deref().is_none_or(str::is_empty)
                    && env::var("CLAUDE_CODE_OAUTH_TOKEN")
                        .ok()
                        .is_none_or(|token| token.trim().is_empty()),
                version: None,
            }))
        },
    )
    .map_err(|_| ())?;
    if let Some(usage) = usage.as_mut()
        && usage.saved_oauth
        && usage.response["rate_limits_available"] == true
        && !usage.response["rate_limits"].is_null()
        && !cfg!(target_os = "macos")
        && active()
        && home.join(".credentials.json").is_file()
        && let Version::Ran {
            success: true,
            output,
        } = run_version(binary, dir, None, &[])
    {
        usage.version = cli_version(&output);
    }
    Ok(usage)
}

fn control_probe<T>(
    binary: &Path,
    dir: &Path,
    entrypoint: Option<&str>,
    home: Option<&Path>,
    environment: &[(String, String)],
    timeout: Duration,
    operation: impl FnOnce(&mut dyn FnMut(&str, Value) -> Result<Value, Failure>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let path = provider_run::binary(binary).map_err(|_| Failure::Other)?;
    let mut command = Command::new(path);
    provider_run::apply_environment(&mut command, environment);
    command.args([
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
        if home.is_some() {
            "--setting-sources=user"
        } else {
            "--setting-sources=user,project,local"
        },
    ]);
    if let Some(home) = home {
        command.env("CLAUDE_CONFIG_DIR", home);
    }
    if !has_managed_mcp_config() {
        command.arg("--strict-mcp-config");
    }
    // Hooks stay off so health checks do not run SessionStart repeatedly.
    command
        .args([
            "--no-session-persistence",
            "--settings",
            r#"{"disableAllHooks":true}"#,
        ])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure(&mut command, entrypoint);
    command
        .env("ENABLE_CLAUDEAI_MCP_SERVERS", "false")
        .env("CLAUDE_CODE_AUTO_CONNECT_IDE", "0")
        .env("CLAUDE_CODE_IDE_SKIP_AUTO_INSTALL", "1")
        .env_remove("FORCE_CODE_TERMINAL")
        .env_remove("NODE_OPTIONS")
        .env_remove("DEBUG");
    let deadline = Instant::now() + timeout;
    let mut tree = Tree::new(&mut command).map_err(|_| Failure::Other)?;
    let (Some(mut input), Some(output)) = (
        tree.child_mut().stdin.take(),
        tree.child_mut().stdout.take(),
    ) else {
        return Err(Failure::Other);
    };
    let (lines, received) = mpsc::channel();
    // fire-and-forget: ends when Claude's output closes, as it exits or is killed.
    thread::spawn(move || {
        let mut reader = BufReader::new(output.take(OUTPUT_LIMIT));
        let mut line = Vec::new();
        while reader
            .read_until(b'\n', &mut line)
            .is_ok_and(|read| read > 0)
        {
            let text = String::from_utf8_lossy(&line).into_owned();
            line.clear();
            if lines.send(text).is_err() {
                break;
            }
        }
    });
    operation(&mut |id, request| {
        let frame = json!({"request_id":id,"type":"control_request","request":request});
        writeln!(input, "{frame}")
            .and_then(|()| input.flush())
            .map_err(|_| Failure::Other)?;
        loop {
            let left = deadline
                .checked_duration_since(Instant::now())
                .ok_or(Failure::TimedOut)?;
            let line = match received.recv_timeout(left) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => return Err(Failure::TimedOut),
                Err(RecvTimeoutError::Disconnected) => return Err(Failure::Other),
            };
            let Ok(mut frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if frame["type"] != "control_response" || frame["response"]["request_id"] != id {
                continue;
            }
            return if frame["response"]["subtype"] == "success" {
                Ok(frame["response"]["response"].take())
            } else {
                Err(Failure::Other)
            };
        }
    })
}

/// Probes one configured Claude instance, which runs in the server's state directory `dir`.
pub(super) fn probe(dir: &Path, binary: &str, environment: &[(String, String)]) -> Status {
    let SettingsEnv {
        base_url,
        entrypoint,
    } = settings_env(settings_paths(dir, environment));
    let entrypoint = entrypoint.as_deref().filter(|name| !name.is_empty());
    let cwd = std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned());
    let context = Context {
        base_url: base_url.or_else(|| super::environment_value(environment, "ANTHROPIC_BASE_URL")),
        config_dir: super::environment_value(environment, "CLAUDE_CONFIG_DIR"),
        cwd: cwd.to_string_lossy().into_owned(),
        timeout: probe_timeout("CLAUDE", CAPABILITIES_TIMEOUT_MS),
    };
    let binary = Path::new(binary);
    status(
        &claude_catalog(),
        run_version(binary, dir, entrypoint, environment),
        || initialize(binary, dir, entrypoint, context.timeout, environment),
        &context,
    )
}

/// A status context with nothing configured.
#[cfg(test)]
fn context() -> Context {
    Context {
        base_url: None,
        config_dir: None,
        cwd: "/state".into(),
        timeout: Duration::from_secs(25),
    }
}

/// A signed-in subscription status of Claude Code `version`, for the overlay test.
#[cfg(test)]
pub(super) fn ready_for_tests(version: &str) -> Status {
    let capabilities = Capabilities {
        subscription_type: Some("max".into()),
        ..Capabilities::default()
    };
    let ran = Version::Ran {
        success: true,
        output: format!("{version} (Claude Code)"),
    };
    status(&claude_catalog(), ran, || Ok(capabilities), &context())
}

/// The status of a Claude that is not installed, for the overlay test.
#[cfg(test)]
pub(super) fn missing_for_tests() -> Status {
    status(&[], Version::Missing, || Err(Failure::Other), &context())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(account: Value) -> Capabilities {
        Capabilities::from_response(&json!({"account":account}))
    }

    fn model(slug: &str, name: &str, min: Option<&str>, legacy: bool) -> ClaudeModel {
        let mut model = json!({"slug":slug,"name":name,"isCustom":false});
        if legacy {
            model["isLegacy"] = json!(true);
        }
        ClaudeModel {
            model,
            min_version: min.map(str::to_owned),
            max_version_exclusive: None,
        }
    }

    fn ran(output: &str) -> Version {
        Version::Ran {
            success: true,
            output: output.into(),
        }
    }

    fn fields(
        catalog: &[ClaudeModel],
        version: Version,
        probed: Result<Capabilities, Failure>,
        context: &Context,
    ) -> Value {
        status(catalog, version, || probed, context).fields(true, "now")
    }

    #[test]
    fn pending_snapshots_wait_for_a_probe_or_say_disabled() {
        let waiting = Status::pending(true).fields(true, "then");
        assert_eq!(waiting["status"], "warning");
        assert_eq!(waiting["installed"], false);
        assert_eq!(waiting["version"], Value::Null);
        assert_eq!(waiting["auth"], json!({"status":"unknown"}));
        assert_eq!(
            waiting["message"],
            "Claude provider status has not been checked in this session yet."
        );
        let disabled = Status::pending(false).fields(false, "then");
        assert_eq!(disabled["status"], "disabled");
        assert_eq!(
            disabled["message"],
            "Claude is disabled in Appz Studio settings."
        );
    }

    #[test]
    fn subscription_labels_follow_node() {
        for (subscription, label) in [
            ("max", "Claude Max Subscription"),
            ("Max 5x", "Claude Max 5x Subscription"),
            ("claude_max_5x_subscription", "Claude Max Subscription"),
            ("max20", "Claude Ultra Subscription"),
            (
                "claudeenterprisesubscription",
                "Claude Enterprise Subscription",
            ),
            ("team", "Claude Team Subscription"),
            ("pro", "Claude Pro Subscription"),
            ("FREE", "Claude Free Subscription"),
            ("my-plan_name", "Claude My Plan Name Subscription"),
            ("acme subscription", "Claude Acme Subscription"),
            ("claude research", "Claude Research Subscription"),
        ] {
            assert_eq!(
                subscription_auth_label(subscription),
                label,
                "{subscription}"
            );
        }
        assert_eq!(subscription_label("  "), None);
    }

    #[test]
    fn only_a_token_source_of_none_disproves_sign_in() {
        let status = |value: Value| account(value).auth_status();
        assert_eq!(status(json!({})), "authenticated");
        assert_eq!(status(json!({"tokenSource":"claudeai"})), "authenticated");
        assert_eq!(status(json!({"tokenSource":"none"})), "unauthenticated");
        assert_eq!(
            status(json!({"tokenSource":"none","apiKeySource":"none"})),
            "unauthenticated"
        );
        for signed_in in [
            json!({"tokenSource":"none","apiKeySource":"env"}),
            json!({"tokenSource":"none","email":"me@example.test"}),
            json!({"tokenSource":"none","subscriptionType":"pro"}),
            json!({"tokenSource":"none","apiProvider":"bedrock"}),
        ] {
            assert_eq!(status(signed_in), "authenticated");
        }
        assert_eq!(
            status(json!({"tokenSource":"none","apiProvider":"firstParty"})),
            "unauthenticated"
        );
    }

    #[test]
    fn auth_metadata_prefers_bedrock_then_an_endpoint_then_the_account() {
        let metadata = |value: Value| account(value).metadata();
        assert_eq!(
            metadata(json!({"apiKeySource":"env","subscriptionType":"max"})),
            Some(json!({"type":"apiKey","label":"Claude API Key"}))
        );
        assert_eq!(
            metadata(json!({"tokenSource":"ANTHROPIC_AUTH_TOKEN"})),
            Some(json!({"type":"apiKey","label":"Claude API Key"}))
        );
        assert_eq!(
            metadata(json!({"subscriptionType":"max"})),
            Some(json!({"type":"max","label":"Claude Max Subscription"}))
        );
        assert_eq!(metadata(json!({"tokenSource":"claudeai"})), None);
        assert_eq!(
            account(json!({"apiProvider":"bedrock"})).api_provider_metadata(),
            Some(json!({"type":"bedrock","label":"Amazon Bedrock"}))
        );
        assert_eq!(
            account(json!({"apiProvider":"vertex"})).api_provider_metadata(),
            None
        );
        let ready = |base_url: Option<&str>, value: Value| {
            let context = Context {
                base_url: base_url.map(str::to_owned),
                ..context()
            };
            fields(&[], ran("2.1.0\n"), Ok(account(value)), &context)
        };
        let bedrock = ready(
            Some("https://proxy.example.test"),
            json!({"apiProvider":"bedrock","email":"me@example.test"}),
        );
        assert_eq!(
            bedrock["auth"],
            json!({"status":"authenticated","email":"me@example.test","type":"bedrock",
                "label":"Amazon Bedrock"})
        );
        let proxied = ready(
            Some(" https://llm.example.test:8443/v1 "),
            json!({"tokenSource":"none","apiKeySource":"env"}),
        );
        assert_eq!(
            proxied["auth"],
            json!({"status":"authenticated","type":"customEndpoint",
                "label":"Custom API endpoint","endpoint":"https://llm.example.test:8443"})
        );
        // A proxy's credentials cannot be checked, so a signed-out account is still ready.
        let unchecked = ready(Some("http://localhost:4000"), json!({"tokenSource":"none"}));
        assert_eq!(unchecked["status"], "ready");
        assert_eq!(unchecked["auth"]["endpoint"], "http://localhost:4000");
    }

    #[test]
    fn only_a_foreign_endpoint_is_custom() {
        for (url, custom) in [
            (None, false),
            (Some(""), false),
            (Some("not a url"), false),
            (Some("https://api.anthropic.com"), false),
            (Some(" https://API.anthropic.com/v1 "), false),
            (Some("ftp://llm.example.test"), false),
            (Some("https://llm.example.test"), true),
            (Some("http://127.0.0.1:8080/path"), true),
        ] {
            assert_eq!(custom_endpoint(url).is_some(), custom, "{url:?}");
        }
    }

    #[test]
    fn spawn_failures_and_failed_runs_are_errors() {
        let failed = |version| fields(&[], version, Err(Failure::Other), &context());
        let missing = failed(Version::Missing);
        assert_eq!(missing["installed"], false);
        assert_eq!(missing["status"], "error");
        assert_eq!(
            missing["message"],
            "Claude Agent CLI (`claude`) was not found on PATH."
        );
        let cannot = failed(Version::Failed);
        assert_eq!(cannot["installed"], true);
        assert_eq!(
            cannot["message"],
            "Failed to execute Claude Agent CLI health check."
        );
        assert_eq!(
            failed(Version::TimedOut)["message"],
            "Claude Agent CLI is installed but failed to run. Timed out while running command."
        );
        // A failed run reports no version, whatever it printed.
        let exited = failed(Version::Ran {
            success: false,
            output: "mise 2.1.0\n".into(),
        });
        assert_eq!(exited["version"], Value::Null);
        assert_eq!(
            exited["message"],
            "Claude Agent CLI is installed but failed to run."
        );
    }

    #[test]
    fn a_failed_capability_probe_is_a_warning_naming_why() {
        let warned = |failure| fields(&[], ran("2.1.0 (Claude Code)"), Err(failure), &context());
        let failed = warned(Failure::Other);
        assert_eq!(failed["status"], "warning");
        assert_eq!(failed["installed"], true);
        assert_eq!(failed["version"], "2.1.0");
        assert_eq!(failed["auth"], json!({"status":"unknown"}));
        assert_eq!(
            failed["message"],
            "Claude Agent CLI failed while checking account status."
        );
        assert_eq!(
            warned(Failure::TimedOut)["message"],
            "Timed out after 25s while checking Claude account status."
        );
        let slow = Context {
            timeout: Duration::from_millis(30_500),
            ..context()
        };
        assert_eq!(
            fields(&[], ran("2.1.0"), Err(Failure::TimedOut), &slow)["message"],
            "Timed out after 30.5s while checking Claude account status."
        );
    }

    #[test]
    fn a_signed_out_account_says_where_to_sign_in() {
        let signed_out = || account(json!({"tokenSource":"none"}));
        let plain = fields(&[], ran("2.1.0"), Ok(signed_out()), &context());
        assert_eq!(plain["status"], "error");
        assert_eq!(plain["auth"], json!({"status":"unauthenticated"}));
        assert_eq!(
            plain["message"],
            "Claude Code is not authenticated. Run `claude auth login` and try again."
        );
        let configured = Context {
            config_dir: Some(r"C:\Users\me\.claude".into()),
            cwd: r"C:\state".into(),
            ..context()
        };
        assert_eq!(
            fields(&[], ran("2.1.0"), Ok(signed_out()), &configured)["message"],
            "Claude could not authenticate. For subscription login, run `claude auth login` on this environment's machine from \"C:\\\\state\", with CLAUDE_CONFIG_DIR set to \"C:\\\\Users\\\\me\\\\.claude\", then start a new thread. For API-key authentication, check this instance's configured credentials."
        );
    }

    #[test]
    fn versions_decide_the_models_and_the_upgrade_message() {
        let catalog = [
            model("new", "Claude New", Some("2.1.300"), false),
            model("newer", "Claude Newer", Some("2.1.321"), false),
            model("old", "Claude Old", Some("2.1.100"), true),
            model("any", "Claude Any", None, false),
        ];
        let supported = |version| {
            catalog
                .iter()
                .filter(|entry| supports(entry, version))
                .map(|entry| entry.model["slug"].as_str().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(supported(Some("2.1.299")), ["old", "any"]);
        assert_eq!(supported(Some("2.1.300")), ["new", "old", "any"]);
        assert_eq!(supported(Some("2.1.321-beta.1")), ["new", "old", "any"]);
        assert_eq!(supported(None), ["any"]);
        let capped = ClaudeModel {
            max_version_exclusive: Some("3.0.0".into()),
            ..model("capped", "Capped", Some("2.0.0"), false)
        };
        assert!(supports(&capped, Some("2.9.9")));
        assert!(!supports(&capped, Some("3.0.0")));
        assert!(!supports(&capped, Some("1.9.9")));

        let ready = |output: &str| {
            fields(
                &catalog,
                ran(output),
                Ok(Capabilities::default()),
                &context(),
            )
        };
        let old = ready("2.1.150 (Claude Code)");
        assert_eq!(
            old["message"],
            "Claude Code v2.1.150 is too old for Claude New. Upgrade to v2.1.300 or newer to access it."
        );
        let current = ready("2.1.400");
        assert!(current.get("message").is_none());
        // Without a version every model that needs one is unavailable.
        assert_eq!(
            ready("Claude Code")["message"],
            "Claude Code the installed version is too old for Claude Old. Upgrade to v2.1.100 or newer to access it."
        );

        let status = |output: &str| {
            status(
                &catalog,
                ran(output),
                || Ok(Capabilities::default()),
                &context(),
            )
        };
        let required = status("2.1.299").update_required(&catalog);
        assert_eq!(
            required,
            [
                json!({"slug":"new","name":"Claude New","minVersion":"2.1.300"}),
                json!({"slug":"newer","name":"Claude Newer","minVersion":"2.1.321"}),
            ]
        );
        assert!(status("2.1.400").update_required(&catalog).is_empty());
        assert!(status("Claude Code").update_required(&catalog).is_empty());
    }

    #[test]
    fn the_registry_keeps_models_and_gives_a_pinned_row_the_default() {
        let effort = json!({"optionDescriptors":[{"id":"effort"}]});
        let previous = json!([
            {"slug":"a","name":"A","isDefault":true,"aliases":["x"],"capabilities":effort},
            {"slug":"b","name":"B"},
            {"slug":"c","name":"mine","isCustom":true},
            {"slug":"new","name":"New"},
            {"slug":"old","name":"Old","isLegacy":true},
        ]);
        // The default is pinned by name, so it is a custom row now; Claude Code is too old for `new`.
        let next = vec![
            json!({"slug":"a","name":"Pinned","isCustom":true,"aliases":["y"],
                "capabilities":{"optionDescriptors":[]}}),
            json!({"slug":"b","name":"B"}),
        ];
        let merged = merge_models(&previous, next, &[json!({"slug":"new"})]);
        assert_eq!(
            merged,
            [
                json!({"slug":"a","name":"Pinned","isCustom":true,"isDefault":true,
                    "aliases":["y","x"],"capabilities":effort}),
                json!({"slug":"b","name":"B"}),
                json!({"slug":"old","name":"Old","isLegacy":true}),
            ]
        );
        // With nothing of its own the probe lists what the registry had, bar custom rows and
        // models an upgrade unlocks.
        let kept = merge_models(&previous, Vec::new(), &[json!({"slug":"new"})]);
        let slugs: Vec<_> = kept.iter().map(|m| m["slug"].as_str().unwrap()).collect();
        assert_eq!(slugs, ["a", "b", "old"]);
    }

    #[test]
    fn slash_commands_start_with_compact_and_merge_by_name() {
        let commands = parse_commands(&json!([
            {"name":" init ","description":" Set up ","argumentHint":" [path] "},
            {"name":"Compact","description":"ignored","argumentHint":"[focus]"},
            {"name":"INIT","description":"later","argumentHint":"later"},
            {"name":"review","description":"","argumentHint":""},
            {"name":"  "},
            {"description":"nameless"},
            "text",
        ]));
        let capabilities = Capabilities {
            slash_commands: dedupe(commands),
            ..Capabilities::default()
        };
        let probed = status(&[], ran("2.1.0"), || Ok(capabilities), &context());
        let (version, listing) = probed.listing().unwrap();
        assert_eq!(version, Some("2.1.0"));
        assert_eq!(
            listing,
            json!([
                {"name":"compact","description":"Summarize the conversation and reduce context usage",
                    "input":{"hint":"[focus]"}},
                {"name":"init","description":"Set up","input":{"hint":"[path]"}},
                {"name":"review"},
            ])
        );
        // A probe that never got as far as a version lists nothing.
        let missing = status(&[], Version::Missing, || Err(Failure::Other), &context());
        assert!(missing.listing().is_none());
    }

    #[test]
    fn versions_come_from_the_first_semver_in_the_output() {
        for (output, version) in [
            ("2.1.0 (Claude Code)\n\n", Some("2.1.0")),
            ("claude v2.1.5\n", Some("2.1.5")),
            ("\nwarning: 1.2.3.4\n", Some("1.2.3")),
            ("2.1\n", None),
            ("x2.1.0\n", None),
            ("tool 0.9.1 claude 2.1.0", Some("0.9.1")),
        ] {
            assert_eq!(cli_version(output).as_deref(), version, "{output:?}");
        }
    }

    #[test]
    fn settings_files_add_the_endpoint_and_a_wrongly_typed_file_adds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let read = |text: &str| {
            fs::write(&path, text).unwrap();
            settings_env(vec![dir.path().join("absent.json"), path.clone()])
        };
        let commented = read(
            "{\n  // proxy\n  \"env\": {\"ANTHROPIC_BASE_URL\": \"https://llm.example.test\", /* x */\n \"CLAUDE_CODE_ENTRYPOINT\": \"x\",},\n}",
        );
        assert_eq!(
            commented.base_url.as_deref(),
            Some("https://llm.example.test")
        );
        assert_eq!(commented.entrypoint.as_deref(), Some("x"));
        for text in [
            r#"{"env":{"ANTHROPIC_BASE_URL":8080,"CLAUDE_CODE_ENTRYPOINT":"x"}}"#,
            r#"{"env":null}"#,
            r#"{"env":{"OTHER":1}}"#,
            "[]",
            "{",
        ] {
            let found = read(text);
            assert!(
                found.base_url.is_none() && found.entrypoint.is_none(),
                "{text}"
            );
        }
    }

    /// A real probe of the `status_claude` fixture, as the parity scenario runs it.
    #[test]
    fn probes_a_fake_claude() {
        let dir = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/status_claude.rs");
        let exe = dir
            .path()
            .join(format!("claude-fixture{}", env::consts::EXE_SUFFIX));
        let built = Command::new("rustc")
            .args(["--edition", "2024"])
            .arg(source)
            .arg("-o")
            .arg(&exe)
            .status()
            .unwrap();
        assert!(built.success());
        let home = dir.path().join("claude-profile");
        fs::create_dir(&home).unwrap();
        fs::write(
            home.join("settings.json"),
            r#"{"env":{"CLAUDE_CODE_ENTRYPOINT":"fixture-entrypoint"}}"#,
        )
        .unwrap();
        let settings = json!({"providerInstances":{"fixture":{
            "driver":"claudeAgent", "config":{"binaryPath":exe,"homePath":home},
            "environment":[{"name":"T3_TEST_CLAUDE_PROBE","value":"fixture-env"}]
        }}});
        fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
        fs::write(
            exe.with_extension("txt"),
            "--version	2.1.150 (Claude Code)
initialize	{}
",
        )
        .unwrap();
        crate::provider_status::refresh(dir.path(), Some("fixture"));
        for mode in ["version", "initialize"] {
            let seen = fs::read_to_string(exe.with_extension(mode)).unwrap();
            assert!(seen.contains(r#"entrypoint: Some("fixture-entrypoint")"#));
            assert!(seen.contains(r#"probe marker: Some("fixture-env")"#));
            assert!(seen.contains(&format!("config dir: Some({:?})", home.to_str().unwrap())));
        }
        let run = |table: &str| {
            fs::write(exe.with_extension("txt"), table).unwrap();
            probe(dir.path(), exe.to_str().unwrap(), &[])
        };
        let account = r#"{"commands":[{"name":"init","description":"Set up","argumentHint":"[path]"},{"name":"compact","description":"x"}],"models":[],"account":{"email":"me@example.test","subscriptionType":"max","tokenSource":"claudeai","apiKeySource":"none"}}"#;
        let ready = run(&format!(
            "--version\t2.1.150 (Claude Code)\ninitialize\t{account}\n"
        ));
        let fields = ready.fields(true, "now");
        assert_eq!(fields["status"], "ready");
        assert_eq!(fields["version"], "2.1.150");
        assert_eq!(
            fields["auth"],
            json!({"status":"authenticated","email":"me@example.test","type":"max",
                "label":"Claude Max Subscription"})
        );
        let (_, commands) = ready.listing().unwrap();
        assert_eq!(commands[0]["name"], "compact");
        assert_eq!(commands[0]["input"], Value::Null);
        assert_eq!(commands[1]["input"]["hint"], "[path]");
        // The request and arguments are the Agent SDK's.
        let seen = fs::read_to_string(exe.with_extension("initialize")).unwrap();
        assert!(seen.contains(
            r#"args: ["--output-format","stream-json","--verbose","--input-format","stream-json","--setting-sources=user,project,local","#
        ));
        assert!(
            seen.contains(
                r#""--no-session-persistence","--settings","{\"disableAllHooks\":true}"]"#
            )
        );
        assert!(seen.contains(r#""subtype":"initialize""#));
        assert!(seen.contains("entrypoint: Some(\"t3-code\")"));
        assert!(seen.contains("claudecode: None"));
        assert!(seen.contains(dir.path().file_name().unwrap().to_str().unwrap()));

        let signed_out = run(
            "--version\t2.1.150\ninitialize\t{\"commands\":[],\"account\":{\"tokenSource\":\"none\",\"apiKeySource\":\"none\"}}\n",
        );
        assert_eq!(
            signed_out.fields(true, "now")["auth"]["status"],
            "unauthenticated"
        );
        let refused = run("--version\t2.1.150\ninitialize\tERROR\tno way\n");
        assert_eq!(
            refused.fields(true, "now")["message"],
            "Claude Agent CLI failed while checking account status."
        );
        let silent = run("--version\t2.1.150\ninitialize\tEXIT\n");
        assert_eq!(silent.fields(true, "now")["status"], "warning");
        let broken = run("initialize\tEXIT\n");
        assert_eq!(
            broken.fields(true, "now")["message"],
            "Claude Agent CLI is installed but failed to run."
        );
        assert_eq!(
            probe(dir.path(), "missing-claude-for-status-test", &[]).fields(true, "now")["installed"],
            false
        );
    }
}
