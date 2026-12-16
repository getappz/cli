//! What each listed Codex and Claude instance last reported when probed: its install state,
//! version, sign-in and the reason it cannot run. Node's provider registry keeps the same
//! snapshots, probes in the background and pushes `providerStatuses`; here a probe's result lands
//! in `STATUSES`, the catalog (`provider_jobs::catalog`) and `server.getConfig` overlay it onto
//! their pending entries (Node's `makePendingCodexProvider` and `makePendingClaudeProvider`), and
//! `generation` tells config subscribers to look again.
pub(crate) mod acp_auth_state;
mod acp_registry;
mod antigravity;
mod claude;
pub(crate) use claude::has_managed_mcp_config;
mod codex;
mod codex_models;
mod cursor;
mod fx;
mod kiro;
pub(crate) mod semver;
pub(crate) mod update;
mod url_auth;
mod version;

use crate::provider_run::Provider;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

pub(crate) use claude::{
    Status as ClaudeStatus, supports as claude_supports, usage_limits as claude_limits,
};
pub(crate) use codex::Status;
pub(crate) use kiro::{
    RUNTIME_MODES as KIRO_RUNTIME_MODES, Status as KiroStatus, acp_command as kiro_acp_command,
    slash_commands as kiro_slash_commands,
};
pub(crate) use fx::{Status as FxStatus, default_choice as fx_default_choice};
pub(crate) use antigravity::{
    Auth as AntigravityAuth, DEFAULT_MODEL_ALIAS as ANTIGRAVITY_DEFAULT_MODEL,
    Executable as AntigravityExecutable, SECRET_REDACTED as ANTIGRAVITY_SECRET_REDACTED,
    Status as AntigravityStatus, command_candidates as antigravity_command_candidates,
    profile_directory as antigravity_profile, resolve_executable as antigravity_executable,
    runtime_refusal as antigravity_runtime_refusal, session_started as antigravity_session_started,
    session_update as antigravity_session_update, sign_in_required as antigravity_sign_in_required,
    usage_limits as antigravity_limits,
};
pub(crate) use url_auth::{
    accept as accept_url_auth, action as url_auth_action, is_elicitation,
    request as request_url_auth,
};
use claude::{cli_version, drain};

pub(crate) fn supports_managed_codex(version: &str) -> bool {
    let catalog: Value = serde_json::from_str(crate::provider_jobs::MODEL_MANIFEST).unwrap_or_default();
    catalog["compatibility"].as_array().and_then(|policies| {
        policies.iter().find(|policy| policy["driver"] == "codex"
            && policy["t3CodeRange"].as_str().is_some_and(|range| semver::satisfies_range(env!("CARGO_PKG_VERSION"), range)))
    }).and_then(|policy| {
        policy["ranges"].as_array()?.iter().find(|entry| entry["range"].as_str()
            .is_some_and(|range| semver::satisfies_range(version, range)))
    }).is_some_and(|entry| entry["status"] == "supported")
}

/// What a probe found.
#[derive(Clone)]
enum Probed {
    Codex(Status),
    Claude(ClaudeStatus),
    Kiro(KiroStatus),
    Fx(FxStatus),
    Antigravity(AntigravityStatus),
    Cursor(cursor::Status),
    /// The entry's fields, or nothing when the agent could not be launched.
    AcpRegistry(Option<Value>),
    ConfigurationError(String),
}

type Key = (PathBuf, String);
/// Each probed instance's status and when it was checked.
static STATUSES: LazyLock<Mutex<BTreeMap<Key, (Probed, String)>>> = LazyLock::new(Mutex::default);
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// The latest release each npm-published instance's last lookup found.
static LATEST: LazyLock<Mutex<BTreeMap<Key, version::Latest>>> = LazyLock::new(Mutex::default);
/// The updater each npm-published instance's last probe found, if any.
static UPDATERS: LazyLock<Mutex<BTreeMap<Key, update::Updater>>> = LazyLock::new(Mutex::default);

/// Changes whenever a probe stores a result.
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

pub(crate) fn managed_codex_install_changed(dir: &Path) {
    let instances = crate::provider_jobs::instances(dir);
    STATUSES.lock().unwrap_or_else(|error| error.into_inner()).retain(|(path, id), _| {
        path != dir || !instances.iter().any(|instance| {
            instance.id == *id && instance.provider == Provider::Codex
                && crate::codex_managed::managed(&instance.settings)
        })
    });
    changed();
}

/// Tells config subscribers to look again: what an instance reports changed outside a probe.
fn changed() {
    GENERATION.fetch_add(1, Ordering::Release);
}

/// `resolveProviderProbeTimeoutMs`: `T3CODE_<PROVIDER>_PROBE_TIMEOUT_MS` only extends the default.
fn probe_timeout(provider: &str, default: u64) -> Duration {
    let raw = env::var(format!("T3CODE_{provider}_PROBE_TIMEOUT_MS")).ok();
    Duration::from_millis(probe_timeout_ms(default, raw.as_deref()))
}

/// `resolveProviderProbeTimeoutMs`: an override only extends the default, as JavaScript's `Number`
/// reads it and within a signed 32-bit timer delay.
pub(super) fn probe_timeout_ms(default: u64, raw: Option<&str>) -> u64 {
    let number = match raw.map(str::trim) {
        None | Some("") => Some(0.0),
        Some(text) => {
            let radix = [
                ("0x", 16),
                ("0X", 16),
                ("0o", 8),
                ("0O", 8),
                ("0b", 2),
                ("0B", 2),
            ]
            .into_iter()
            .find_map(|(prefix, radix)| Some((text.strip_prefix(prefix)?, radix)));
            match radix {
                Some((digits, radix)) => u64::from_str_radix(digits, radix).ok().map(|n| n as f64),
                None => text.parse().ok(),
            }
        }
    };
    number
        .filter(|n| n.fract() == 0.0 && *n > default as f64 && *n <= 2_147_483_647.0)
        .map_or(default, |n| n as u64)
}

/// How a probe's command ended.
enum Ran {
    /// The binary is not there.
    Missing,
    /// It could not be started or watched.
    Failed,
    TimedOut,
    Exited {
        code: i32,
        stdout: String,
        stderr: String,
    },
}

/// Runs `binary args` without input or mise downloads (`providerProbeEnvironment`) until
/// `timeout`, in the server's working directory.
fn run_cli(
    binary: &str,
    args: &[&str],
    timeout: Duration,
    environment: &[(String, String)],
) -> Ran {
    run_cli_in(
        binary,
        args,
        timeout,
        None,
        environment,
        &[("MISE_OFFLINE", "1")],
    )
}

fn environment_value(environment: &[(String, String)], name: &str) -> Option<String> {
    environment
        .iter()
        .rev()
        .find(|(key, _)| key == name || (cfg!(windows) && key.eq_ignore_ascii_case(name)))
        .map(|(_, value)| value.clone())
        .or_else(|| env::var(name).ok())
}

/// [`run_cli`] in `cwd` with `env` added to the server's environment.
fn run_cli_in(
    binary: &str,
    args: &[&str],
    timeout: Duration,
    cwd: Option<&Path>,
    environment: &[(String, String)],
    overrides: &[(&str, &str)],
) -> Ran {
    use std::{
        process::{Command, Stdio},
        time::Instant,
    };
    let Ok(path) = crate::provider_run::binary(Path::new(binary)) else {
        return Ran::Missing;
    };
    let mut command = Command::new(path);
    crate::provider_run::apply_environment(&mut command, environment);
    command
        .args(args)
        .envs(overrides.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut tree = match crate::provider_run::Tree::new(&mut command) {
        Ok(tree) => tree,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ran::Missing,
        Err(_) => return Ran::Failed,
    };
    let (Some(stdout), Some(stderr)) = (
        tree.child_mut().stdout.take(),
        tree.child_mut().stderr.take(),
    ) else {
        return Ran::Failed;
    };
    let (stdout, stderr) = (drain(stdout), drain(stderr));
    let deadline = Instant::now() + timeout;
    loop {
        match tree.try_wait() {
            Ok(Some(status)) => {
                let grace = deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(250));
                let read = |pipe: &std::sync::mpsc::Receiver<String>| {
                    pipe.recv_timeout(grace).unwrap_or_default()
                };
                return Ran::Exited {
                    code: status.code().unwrap_or(-1),
                    stdout: read(&stdout),
                    stderr: read(&stderr),
                };
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => return Ran::TimedOut,
            Err(_) => return Ran::Failed,
        }
    }
}

/// Probes the enabled instances, or only `selected`, and waits for every answer. A disabled
/// instance is never probed: its pending entry already says so.
pub(crate) fn refresh(dir: &Path, selected: Option<&str>) {
    use crate::serve::provider_configuration;

    let probes = {
        // Resolve the environment against the same settings snapshot as the turn launcher.
        let _settings = provider_configuration::lock_settings();
        crate::provider_jobs::instances(dir)
            .into_iter()
            .filter(|i| i.enabled && selected.is_none_or(|id| id == i.id))
            .filter(|i| {
                matches!(
                    i.provider,
                    Provider::Codex | Provider::Claude | Provider::Kiro | Provider::Fx | Provider::Antigravity
                        | Provider::LocalAcp
                ) || (i.provider == Provider::Cursor && crate::provider_run::cursor::worker_available())
            })
            .map(|instance| {
                let environment = if instance.provider == Provider::LocalAcp {
                    // `acp_launch` resolves the agent's own environment.
                    Ok(Vec::new())
                } else if instance.provider == Provider::Antigravity {
                    provider_configuration::path_environment(dir, &instance.id, &instance.settings)
                        .map(|path| path.into_iter().collect())
                } else {
                    provider_configuration::environment(dir, &instance.id, &instance.settings)
                };
                (instance, environment)
            })
            .collect::<Vec<_>>()
    };
    thread::scope(|scope| {
        for (instance, environment) in probes {
            scope.spawn(move || {
                let span = crate::observability::Span::start(
                    "refreshInstance",
                    crate::observability::Kind::Internal,
                    serde_json::json!({"provider.instanceId": instance.id, "provider.driver": instance.provider.driver()}),
                    None,
                );
                let checked_at =
                    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                let (status, environment) = match environment {
                    Ok(environment) => (
                        probe_instance(dir, &instance, &environment)
                            .unwrap_or_else(Probed::ConfigurationError),
                        environment,
                    ),
                    Err(error) => (Probed::ConfigurationError(error), Vec::new()),
                };
                let lookup = latest_lookup(dir, &instance, &status, environment);
                STATUSES
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert((dir.to_owned(), instance.id.clone()), (status, checked_at));
                GENERATION.fetch_add(1, Ordering::Release);
                span.finish(crate::observability::Exit::Success);
                if let Some(lookup) = lookup {
                    // Detached: a status never waits on the registry; the advisory follows it.
                    thread::spawn(lookup);
                }
            });
        }
    });
}

/// What looks up the latest release after a probe (Node's `enrichProviderSnapshotWithVersionAdvisory`),
/// or `None` when Node would not: the setting is off, or no installed version was found. Either
/// way the previous answer is dropped.
fn latest_lookup(
    dir: &Path,
    instance: &crate::provider_jobs::Instance,
    status: &Probed,
    environment: Vec<(String, String)>,
) -> Option<impl FnOnce() + Send + 'static> {
    let key = (dir.to_owned(), instance.id.clone());
    LATEST.lock().unwrap_or_else(|error| error.into_inner()).remove(&key);
    let driver = instance.provider.driver();
    version::package(driver)?;
    // Node offers the update action whether or not update checks are on.
    let updater = update::resolve_instance(instance, &environment);
    {
        let mut updaters = UPDATERS.lock().unwrap_or_else(|error| error.into_inner());
        match &updater {
            Some(updater) => updaters.insert(key.clone(), updater.clone()),
            None => updaters.remove(&key),
        };
    }
    let fields = match status {
        Probed::Codex(status) => status.fields(true, ""),
        Probed::Claude(status) => status.fields(true, ""),
        _ => return None,
    };
    let current = fields["version"].as_str().filter(|_| fields["installed"] == true)?;
    let checks = crate::serve::rpc_config::get_settings(dir)["enableProviderUpdateChecks"] != false;
    if !checks || current.is_empty() || crate::codex_managed::managed(&instance.settings) {
        return None;
    }
    let install_path = crate::provider_run::binary_on_instance_path(
        instance.provider,
        PathBuf::from(&instance.binary),
        &environment,
    )
    .and_then(|binary| crate::provider_run::binary(&binary))
    .ok()
    .and_then(|binary| std::fs::canonicalize(binary).ok())
    .map(|path| dunce_path(&path));
    let dir = dir.to_owned();
    Some(move || {
        let version = update::latest(&dir, driver, updater.as_ref(), &environment, false);
        let checked_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        LATEST
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(key, version::Latest { version, checked_at, install_path });
        changed();
    })
}

/// A canonical path as the user would write it, without Windows' verbatim prefix.
fn dunce_path(path: &Path) -> String {
    let text = path.display().to_string();
    text.strip_prefix(r"\\?\").map_or(text.clone(), str::to_owned)
}

fn probe_instance(
    dir: &Path,
    instance: &crate::provider_jobs::Instance,
    environment: &[(String, String)],
) -> Result<Probed, String> {
    use crate::{provider_run, serve::provider_configuration};

    if instance.provider == Provider::Codex && crate::codex_managed::managed(&instance.settings) {
        return Ok(Probed::Codex(codex::probe_managed(
            dir, &instance.id, &instance.settings, environment.to_vec(),
        )));
    }
    if instance.provider == Provider::LocalAcp {
        let config = &instance.settings["config"];
        return Ok(Probed::AcpRegistry(acp_registry::probe(dir, &instance.id, config)));
    }
    if instance.provider == Provider::Cursor {
        return Ok(Probed::Cursor(cursor::probe(dir, &instance.id, environment)));
    }
    if instance.provider == Provider::Antigravity {
        let config = provider_configuration::antigravity_config(
            dir,
            &instance.id,
            instance.settings["config"].clone(),
        )?;
        return Ok(Probed::Antigravity(AntigravityStatus::probe(dir, &config, environment)));
    }
    let executable = provider_run::binary_on_instance_path(
        instance.provider,
        PathBuf::from(&instance.binary),
        environment,
    )?;
    let binary = executable
        .to_str()
        .ok_or("Invalid provider executable path")?;
    Ok(match instance.provider {
        Provider::Codex => {
            let args = provider_run::launch_args(
                instance.provider, &instance.settings["config"], environment, true,
            )?;
            Probed::Codex(codex::probe(binary, environment, &args))
        }
        Provider::Claude => Probed::Claude(claude::probe(dir, binary, environment)),
        Provider::Kiro => Probed::Kiro(kiro::probe(binary, environment)),
        Provider::Fx => Probed::Fx(fx::probe(binary, environment)),
        _ => unreachable!("provider has no status probe"),
    })
}

/// Probes every enabled instance without holding up the caller, as Node does at startup.
pub(crate) fn start(dir: PathBuf) {
    // fire-and-forget: nothing waits on the probes; each stores its own result as it finishes.
    tokio::task::spawn_blocking(move || refresh(&dir, None));
}

/// Replaces the status of each probed, enabled entry of `providers`, and a pending message goes
/// with it. An answered Codex probe also lists its models, skills and slash commands, and the
/// entry's pending models are its custom ones; an answered Claude probe lists the models its
/// version can run, from the pending ones, and its slash commands.
pub(crate) fn overlay(dir: &Path, providers: &mut [Value]) {
    let statuses = STATUSES.lock().unwrap_or_else(|error| error.into_inner());
    let latest = LATEST.lock().unwrap_or_else(|error| error.into_inner());
    let updaters = UPDATERS.lock().unwrap_or_else(|error| error.into_inner());
    let claude_catalog = LazyLock::new(crate::provider_jobs::claude_catalog);
    for provider in providers.iter_mut().filter(|p| p["enabled"] == true) {
        let Some(id) = provider["instanceId"].as_str().map(str::to_owned) else {
            continue;
        };
        let id = id.as_str();
        let key = (dir.to_owned(), id.to_owned());
        if let Some(entry) = provider.as_object_mut() {
            update::apply_state(&key, entry);
        }
        let Some((probed, checked_at)) = statuses.get(&key) else {
            continue;
        };
        match (provider["driver"].as_str(), probed) {
            (Some("codex"), Probed::Codex(status)) => {
                let listing = status.listing(&provider["models"]);
                let Some(entry) = provider.as_object_mut() else {
                    continue;
                };
                apply(entry, status.fields(true, checked_at));
                if let Some((models, skills, slash_commands)) = listing {
                    entry.insert("models".into(), models);
                    entry.insert("skills".into(), skills);
                    entry.insert("slashCommands".into(), slash_commands);
                }
                let required = status.update_required(&entry["models"]);
                set_update_required(entry, required);
            }
            (Some("claudeAgent"), Probed::Claude(status)) => {
                let required = status.update_required(&claude_catalog);
                let listing = status.listing().map(|(version, commands)| {
                    let models = crate::provider_jobs::claude_models_for(
                        dir,
                        id,
                        &claude_catalog,
                        version,
                    );
                    // The pending models are what the registry had before the probe.
                    let models = claude::merge_models(&provider["models"], models, &required);
                    (models, commands)
                });
                let Some(entry) = provider.as_object_mut() else {
                    continue;
                };
                apply(entry, status.fields(true, checked_at));
                if let Some((models, commands)) = listing {
                    entry.insert("models".into(), models.into());
                    entry.insert("skills".into(), Value::Array(Vec::new()));
                    entry.insert("slashCommands".into(), commands);
                }
                set_update_required(entry, required);
            }
            (Some("kiro"), Probed::Kiro(status)) => {
                let models = status.models(&crate::provider_jobs::custom_models(dir, id));
                let Some(entry) = provider.as_object_mut() else {
                    continue;
                };
                apply(entry, status.fields(true, checked_at));
                entry.insert("models".into(), models.into());
            }
            (Some("antigravity"), Probed::Antigravity(status)) => {
                let config = crate::provider_jobs::instance_config(dir, id);
                let fields = status.fields(dir, id, &config, true, checked_at);
                let Some(entry) = provider.as_object_mut() else {
                    continue;
                };
                apply(entry, fields);
            }
            (Some("cursor"), Probed::Cursor(status)) if provider["installed"] == true => {
                let models = status.models(&crate::provider_jobs::custom_models(dir, id));
                let Some(entry) = provider.as_object_mut() else {
                    continue;
                };
                apply(entry, status.fields());
                entry.insert("checkedAt".into(), checked_at.clone().into());
                if let Some(models) = models {
                    entry.insert("models".into(), models.into());
                }
            }
            (Some("fx"), Probed::Fx(status)) => {
                let models = status.models(&crate::provider_jobs::custom_models(dir, id));
                let Some(entry) = provider.as_object_mut() else {
                    continue;
                };
                apply(entry, status.fields(true, checked_at));
                entry.insert("models".into(), models.into());
            }
            (Some("acpRegistry"), Probed::AcpRegistry(Some(fields))) => {
                if let Some(entry) = provider.as_object_mut() {
                    apply(entry, fields.clone());
                    entry.insert("checkedAt".into(), checked_at.clone().into());
                    acp_auth_state::apply(dir, &key.1, entry);
                }
            }
            (_, Probed::ConfigurationError(message)) => {
                if let Some(entry) = provider.as_object_mut() {
                    apply(
                        entry,
                        serde_json::json!({
                            "status":"error", "auth":{"status":"unknown"},
                            "message":message, "checkedAt":checked_at,
                        }),
                    );
                }
            }
            _ => {}
        }
        let Some(entry) = provider.as_object_mut() else {
            continue;
        };
        if entry.get("driver").and_then(Value::as_str).and_then(version::package).is_some() {
            let current = entry.get("version").and_then(Value::as_str).filter(|_| entry.get("installed") == Some(&Value::Bool(true)));
            let mut advisory = version::advisory(current, latest.get(&key), checked_at);
            update::apply_to_advisory(&mut advisory, updaters.get(&key));
            entry.insert("versionAdvisory".into(), advisory);
        }
        version::apply_compatibility(entry);
    }
    drop(statuses);
    // Only a live request shows, as Node's `applyAcpRegistryUrlAuthAction` does.
    for provider in providers.iter_mut().filter(|p| p["enabled"] == true && p["driver"] == "acpRegistry") {
        let action = provider["instanceId"].as_str().and_then(|id| url_auth::current(dir, id));
        if let Some(auth) = provider["auth"].as_object_mut() {
            match action {
                Some(action) => auth.insert("action".into(), action),
                None => auth.remove("action"),
            };
        }
    }
}

/// A probe's fields replace the entry's, and its pending message with them.
fn apply(entry: &mut serde_json::Map<String, Value>, fields: Value) {
    entry.remove("message");
    if let Value::Object(fields) = fields {
        entry.extend(fields);
    }
}

fn set_update_required(entry: &mut serde_json::Map<String, Value>, required: Vec<Value>) {
    if required.is_empty() {
        entry.remove("updateRequiredModels");
    } else {
        entry.insert("updateRequiredModels".into(), required.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_probed_entry_replaces_the_pending_status_and_its_message() {
        let dir = Path::new("overlay-test");
        let pending = Status::pending(true).fields(true, "then");
        let entry = |id: &str, driver: &str| {
            let mut entry = json!({"instanceId":id,"driver":driver,"enabled":true});
            entry
                .as_object_mut()
                .unwrap()
                .extend(pending.as_object().cloned().unwrap());
            entry
        };
        let mut providers = [
            entry("probed", "codex"),
            entry("other", "codex"),
            entry("probed", "claudeAgent"),
        ];
        providers[0]["models"] =
            json!([{"slug":"mine","name":"mine","isCustom":true,"capabilities":null}]);
        let before = generation();
        STATUSES.lock().unwrap().insert(
            (dir.to_owned(), "probed".into()),
            (Probed::Codex(codex::ready_for_tests()), "now".into()),
        );
        GENERATION.fetch_add(1, Ordering::Release);
        assert!(generation() > before);
        overlay(dir, &mut providers);
        assert_eq!(providers[0]["status"], "ready");
        assert_eq!(providers[0]["version"], "1.2.3");
        assert_eq!(providers[0]["checkedAt"], "now");
        assert!(providers[0].get("message").is_none());
        assert_eq!(providers[0]["enabled"], true);
        // The probe's models come first, then the custom ones; the commands come with them.
        let slugs: Vec<_> = providers[0]["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["slug"].as_str().unwrap())
            .collect();
        assert_eq!(slugs, ["gpt-5.6-sol", "mine"]);
        assert_eq!(providers[0]["slashCommands"][0]["name"], "compact");
        // Other instances and drivers keep their pending status.
        assert_eq!(providers[1]["status"], "warning");
        assert_eq!(providers[2]["status"], "warning");
        // No lookup yet: the advisory knows only the probed version.
        assert_eq!(providers[0]["versionAdvisory"]["status"], "unknown");
        assert_eq!(providers[0]["versionAdvisory"]["currentVersion"], "1.2.3");
        assert!(providers[1].get("versionAdvisory").is_none());
        LATEST.lock().unwrap().insert(
            (dir.to_owned(), "probed".into()),
            version::Latest { version: Some("1.3.0".into()), checked_at: "later".into(), install_path: None },
        );
        overlay(dir, &mut providers[..1]);
        assert_eq!(providers[0]["versionAdvisory"]["status"], "behind_latest");
        assert_eq!(providers[0]["versionAdvisory"]["checkedAt"], "later");
        // A disabled instance keeps saying so, whatever an earlier probe found.
        let mut disabled = [entry("probed", "codex")];
        disabled[0]["enabled"] = json!(false);
        overlay(dir, &mut disabled);
        assert_eq!(disabled[0]["status"], "warning");
    }

    #[test]
    fn update_checks_off_or_no_installed_version_looks_nothing_up() {
        let dir = tempfile::tempdir().unwrap();
        let instance = |id: &str| crate::provider_jobs::Instance {
            id: id.into(), provider: Provider::Codex, enabled: true, binary: "codex".into(), settings: json!({}),
        };
        let ready = Probed::Codex(codex::ready_for_tests());
        assert!(latest_lookup(dir.path(), &instance("on"), &ready, Vec::new()).is_some());
        let missing = Probed::Claude(claude::missing_for_tests());
        assert!(latest_lookup(dir.path(), &instance("missing"), &missing, Vec::new()).is_none());
        std::fs::write(dir.path().join("settings.json"), r#"{"enableProviderUpdateChecks":false}"#).unwrap();
        // A stale answer goes with the setting.
        let key = (dir.path().to_owned(), "on".to_owned());
        LATEST.lock().unwrap().insert(key.clone(), version::Latest { version: None, checked_at: "then".into(), install_path: None });
        assert!(latest_lookup(dir.path(), &instance("on"), &ready, Vec::new()).is_none());
        assert!(!LATEST.lock().unwrap().contains_key(&key));
    }

    #[test]
    fn a_probed_claude_lists_the_models_its_version_runs() {
        let dir = Path::new("claude-overlay-test");
        let pending = ClaudeStatus::pending(true).fields(true, "then");
        // The pending models the probe's own are merged with: Opus 5.5 is the default.
        let mut entry = json!({"instanceId":"claude-probed","driver":"claudeAgent","enabled":true,
            "models":[{"slug":"claude-opus-5-5","isDefault":true},
                {"slug":"claude-opus-4-8","isLegacy":true}],
            "slashCommands":[],"skills":[]});
        entry.as_object_mut().unwrap().extend(pending.as_object().cloned().unwrap());
        let mut providers = [entry.clone(), entry.clone()];
        providers[1]["instanceId"] = json!("claude-missing");
        let insert = |id: &str, status: ClaudeStatus| {
            STATUSES.lock().unwrap().insert(
                (dir.to_owned(), id.into()),
                (Probed::Claude(status), "now".into()),
            );
        };
        insert("claude-probed", claude::ready_for_tests("2.1.150"));
        insert("claude-missing", claude::missing_for_tests());
        overlay(dir, &mut providers);
        let ready = &providers[0];
        assert_eq!(ready["status"], "ready");
        assert_eq!(ready["version"], "2.1.150");
        assert_eq!(ready["checkedAt"], "now");
        assert!(ready["message"].as_str().unwrap().starts_with("Claude Code v2.1.150 is too old for "));
        let slugs: Vec<_> = ready["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["slug"].as_str().unwrap())
            .collect();
        // Version 2.1.150 cannot run what needs a newer Claude Code, but runs what needs none.
        // The registry keeps a legacy model it cannot run, and drops one an upgrade would unlock.
        assert!(!slugs.contains(&"claude-opus-5-5"));
        assert!(slugs.contains(&"claude-haiku-4-5") && slugs.contains(&"claude-opus-4-6"));
        assert_eq!(slugs.last(), Some(&"claude-opus-4-8"));
        assert_eq!(ready["modelsIncomplete"], true);
        let required = ready["updateRequiredModels"].as_array().unwrap();
        assert!(required.iter().any(|m| m["slug"] == "claude-opus-5-5" && m["minVersion"] == "2.1.280"));
        assert_eq!(ready["slashCommands"][0]["name"], "compact");
        assert_eq!(ready["skills"], json!([]));
        // A probe that never reached a version keeps the pending lists.
        let missing = &providers[1];
        assert_eq!(missing["status"], "error");
        assert_eq!(missing["installed"], false);
        assert_eq!(missing["models"].as_array().unwrap().len(), 2);
        assert!(missing.get("modelsIncomplete").is_none());
        assert!(missing.get("updateRequiredModels").is_none());
    }

    #[test]
    fn antigravity_refresh_uses_the_instance_path() {
        let home = tempfile::tempdir().unwrap();
        let userdata = home.path().join("userdata");
        let tools = home.path().join("bin");
        std::fs::create_dir(&userdata).unwrap();
        std::fs::create_dir(&tools).unwrap();
        let binary = tools.join(format!("agy{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(std::env::current_exe().unwrap(), binary).unwrap();

        let id = "antigravity-fixture";
        for (path, installed, status) in [(&tools, true, "warning"), (&userdata, false, "error")] {
            let settings = json!({"providerInstances":{(id):{
                "driver":"antigravity", "enabled":true, "config":{"binaryPath":"agy"},
                "environment":[{"name":"PATH","value":path}],
            }}});
            std::fs::write(userdata.join("settings.json"), settings.to_string()).unwrap();
            refresh(&userdata, Some(id));

            let mut entries = [json!({"instanceId":id,"driver":"antigravity","enabled":true})];
            overlay(&userdata, &mut entries);
            assert_eq!(entries[0]["installed"], installed, "{}", entries[0]);
            assert_eq!(entries[0]["status"], status);
        }
    }

    #[test]
    fn cached_cursor_status_does_not_hide_a_missing_worker() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path();
        let id = "cursor-fixture";
        let key = (dir.to_owned(), id.to_owned());
        let status = cursor::probe(dir, id, &[]);
        STATUSES
            .lock()
            .unwrap()
            .insert(key.clone(), (Probed::Cursor(status), "cached".into()));
        let mut entries = [
            json!({"driver":"cursor","instanceId":id,"enabled":true,"installed":false,
                "status":"error","message":"Worker missing","checkedAt":"current"}),
            json!({"driver":"cursor","instanceId":id,"enabled":true,"installed":true,
                "status":"warning","checkedAt":"current"}),
        ];
        overlay(dir, &mut entries);
        STATUSES.lock().unwrap().remove(&key);
        assert_eq!(entries[0]["installed"], false);
        assert_eq!(entries[0]["message"], "Worker missing");
        assert_eq!(entries[0]["checkedAt"], "current");
        assert_eq!(entries[1]["auth"]["status"], "unauthenticated");
        assert_eq!(entries[1]["checkedAt"], "cached");
    }

    #[test]
    fn probe_timeouts_only_extend_the_default() {
        for (raw, expected) in [
            (None, 20_000),
            (Some(""), 20_000),
            (Some("abc"), 20_000),
            (Some("20000"), 20_000),
            (Some("19999"), 20_000),
            (Some("30000.5"), 20_000),
            (Some(" 30000 "), 30_000),
            (Some("3e4"), 30_000),
            (Some("0x7530"), 30_000),
            (Some("0b111010100110000"), 30_000),
            (Some("2147483647"), 2_147_483_647),
            (Some("2147483648"), 20_000),
            (Some("Infinity"), 20_000),
            (Some("-30000"), 20_000),
        ] {
            assert_eq!(probe_timeout_ms(20_000, raw), expected, "{raw:?}");
        }
    }
}
