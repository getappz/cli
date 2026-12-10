use super::{Auth, profile_directory, resolve_executable};
use crate::{
    provider_run::{
        Tree,
        antigravity::{REMOVED_ENV, ca_bundle},
    },
    provider_status::semver::semver,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read},
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const MIN_VERSION: &str = "1.5.22";
const UPDATE: &str = "Update Antigravity to 1.5.22 or newer to see limits.";
const SIGN_IN: &str = "Sign in with Google to see Antigravity limits.";
const FAILED: &str = "Could not read Antigravity limits. Refresh provider status to retry.";
const EMPTY: &str = "Antigravity did not return usable quota information.";
const TOKEN: &str = "antigravity-oauth-token";
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
struct Output {
    status: String,
    command: UsageCommand,
}

#[derive(Deserialize)]
struct UsageCommand {
    name: String,
    data: UsageData,
}

#[derive(Deserialize)]
struct UsageData {
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    name: Option<String>,
    #[serde(default)]
    buckets: Vec<Bucket>,
}

#[derive(Deserialize)]
struct Bucket {
    id: String,
    name: Option<String>,
    window: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

fn quota_windows(stdout: &[u8]) -> Result<Vec<Value>, &'static str> {
    let output: Output =
        serde_json::from_str(String::from_utf8_lossy(stdout).trim()).map_err(|_| FAILED)?;
    if output.status != "SUCCESS" || output.command.name != "usage" {
        return Err(FAILED);
    }
    let mut windows = Vec::new();
    let named = |name: Option<String>, default: &str| {
        name.filter(|name| !name.trim().is_empty())
            .map_or_else(|| default.to_owned(), |name| name.trim().to_owned())
    };
    for group in output.command.data.groups {
        let group_name = named(group.name, "Antigravity");
        for bucket in group.buckets {
            let Some(fraction) = bucket.remaining_fraction.filter(|value| value.is_finite()) else {
                continue;
            };
            let (rank, kind, label, minutes) = match bucket.window.as_deref() {
                Some("5h") => (0, "session", "5-hour".to_owned(), Some(300)),
                Some("weekly") => (1, "weekly", "Weekly".to_owned(), Some(10_080)),
                _ => (2, "other", named(bucket.name, "Quota"), None),
            };
            let used = (1.0 - fraction) * 100.0;
            let percent = if used.is_finite() {
                used.clamp(0.0, 100.0)
            } else {
                0.0
            };
            let mut window = json!({
                "id": bucket.id,
                "kind": kind,
                "label": format!("{group_name} · {label}"),
                "usedPercent": percent,
            });
            if let Some(minutes) = minutes {
                window["windowDurationMins"] = minutes.into();
            }
            if let Some(reset) = bucket
                .reset_time
                .as_deref()
                .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
                .filter(|time| time.timestamp_millis() > 0)
            {
                window["resetsAt"] = reset
                    .with_timezone(&Utc)
                    .to_rfc3339_opts(SecondsFormat::Millis, true)
                    .into();
            }
            windows.push((rank, bucket.id, window));
        }
    }
    if windows.is_empty() {
        return Err(EMPTY);
    }
    let collator = icu_collator::Collator::try_new(Default::default(), Default::default()).ok();
    windows.sort_by(|left, right| {
        left.0.cmp(&right.0).then_with(|| {
            collator
                .as_ref()
                .map_or_else(|| left.1.cmp(&right.1), |c| c.compare(&left.1, &right.1))
        })
    });
    Ok(windows.into_iter().map(|(_, _, window)| window).collect())
}

pub(crate) fn usage_limits(
    dir: &Path,
    id: &str,
    instance: &Value,
    active: impl Fn() -> bool,
) -> Value {
    let checked_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    match read_limits(dir, id, instance, active) {
        Ok(windows) => json!({"checkedAt": checked_at, "windows": windows}),
        Err((reason, message)) => {
            let mut unavailable = json!({"reason": reason});
            if let Some(message) = message {
                unavailable["message"] = message.into();
            }
            json!({"checkedAt": checked_at, "windows": [], "unavailable": unavailable})
        }
    }
}

fn read_limits(
    dir: &Path,
    id: &str,
    instance: &Value,
    active: impl Fn() -> bool,
) -> Result<Vec<Value>, (&'static str, Option<&'static str>)> {
    let failed = |_| ("probeFailed", Some(FAILED));
    let config = &instance["config"];
    if !matches!(
        Auth::of(config).method.as_str(),
        "oauth-personal" | "oauth-business"
    ) {
        return Err(("unsupported", None));
    }
    if !active() {
        return Err(("probeFailed", Some(FAILED)));
    }
    let profile = profile_directory(dir, id);
    let token = profile.join("antigravity-acp").join(TOKEN);
    if !token.try_exists().map_err(failed)? {
        return Err(("unsupported", Some(SIGN_IN)));
    }
    let path = crate::serve::provider_configuration::path_environment(dir, id, instance)
        .map_err(|_| ("probeFailed", Some(FAILED)))?;
    let executable = resolve_executable(
        dir.parent().unwrap_or(dir),
        config["binaryPath"].as_str().unwrap_or(""),
        path.as_slice(),
    )
    .map_err(|_| ("probeFailed", Some(FAILED)))?;
    if executable.version.as_deref().is_some_and(|version| {
        match (semver(version), semver(MIN_VERSION)) {
            (Some(version), Some(minimum)) => version < minimum,
            _ => version < MIN_VERSION,
        }
    }) {
        return Err(("unsupported", Some(UPDATE)));
    }
    if !active() {
        return Err(("probeFailed", Some(FAILED)));
    }

    // A private home per probe keeps renewed credentials from crossing probes and removes the
    // copied OAuth token when the subprocess finishes.
    let mut scratch = tempfile::Builder::new();
    scratch.prefix("usage-home-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        scratch.permissions(fs::Permissions::from_mode(0o700));
    }
    let profile = std::path::absolute(profile).map_err(failed)?;
    let temp = scratch.tempdir_in(profile).map_err(failed)?;
    let home = temp.path();
    let token_dir = home.join(".gemini").join("antigravity-cli");
    fs::create_dir_all(&token_dir).map_err(failed)?;
    let mut destination = fs::OpenOptions::new();
    destination.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        destination.mode(0o600);
    }
    io::copy(
        &mut fs::File::open(token).map_err(failed)?,
        &mut destination.open(token_dir.join(TOKEN)).map_err(failed)?,
    )
    .map_err(failed)?;

    let mut command = Command::new(executable.path);
    configure(&mut command, home, instance);
    let (exit, stdout, stderr) = run(command, active).map_err(failed)?;
    if exit.success() {
        return quota_windows(&stdout).map_err(|message| ("probeFailed", Some(message)));
    }
    let stderr = String::from_utf8_lossy(&stderr);
    if stderr.to_ascii_lowercase().contains("please sign in") {
        Err(("unsupported", Some(SIGN_IN)))
    } else if stderr.contains(r#"unexpected argument "usage""#) {
        Err(("unsupported", Some(UPDATE)))
    } else {
        Err(("probeFailed", Some(FAILED)))
    }
}

fn configure(command: &mut Command, home: &Path, instance: &Value) {
    let env_name = |name: &str| {
        if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name.to_owned()
        }
    };
    let mut inherited: BTreeMap<_, _> = env::vars_os()
        .map(|(key, value)| {
            (
                env_name(&key.to_string_lossy()),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    for entry in instance["environment"].as_array().into_iter().flatten() {
        if let (Some(key), Some(value)) = (entry["name"].as_str(), entry["value"].as_str()) {
            inherited.insert(env_name(key), value.to_owned());
        }
    }
    let ssh = inherited
        .get("SSH_CONNECTION")
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| "127.0.0.1 0 127.0.0.1 0".into());
    let inherited: Vec<_> = inherited
        .into_iter()
        .filter(|(key, _)| !REMOVED_ENV.contains(&key.to_ascii_uppercase().as_str()))
        .collect();
    command
        .args(["usage", "--json"])
        .current_dir(home)
        .env_clear()
        .envs(inherited.iter().map(|(key, value)| (key, value)))
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("SSH_CONNECTION", ssh)
        .env("AGY_ACP_FORCE_FILE_STORAGE", "1")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !inherited
        .iter()
        .any(|(key, _)| matches!(key.as_str(), "SSL_CERT_FILE" | "SSL_CERT_DIR"))
        && let Some(bundle) = ca_bundle(&inherited)
    {
        command.env("SSL_CERT_FILE", bundle);
    }
}

fn run(
    mut command: Command,
    active: impl Fn() -> bool,
) -> io::Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    if !active() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let deadline = Instant::now() + TIMEOUT;
    let mut tree = Tree::new(&mut command)?;
    let (Some(stdout), Some(stderr)) = (
        tree.child_mut().stdout.take(),
        tree.child_mut().stderr.take(),
    ) else {
        return Err(io::ErrorKind::BrokenPipe.into());
    };
    let stdout = collect(stdout, 256 * 1024);
    let stderr = collect(stderr, 16 * 1024);
    let mut status = None;
    let mut out = None;
    let mut err = None;
    while active() && Instant::now() < deadline {
        if status.is_none() {
            status = tree.try_wait()?;
        }
        if out.is_none() {
            out = received(&stdout)?;
        }
        if err.is_none() {
            err = received(&stderr)?;
        }
        match (status, out.take(), err.take()) {
            (Some(exit), Some(out), Some(err)) => return Ok((exit, out, err)),
            (_, pending_out, pending_err) => {
                out = pending_out;
                err = pending_err;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(io::ErrorKind::TimedOut.into())
}

fn collect(
    mut pipe: impl Read + Send + 'static,
    limit: u64,
) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = (&mut pipe)
            .take(limit)
            .read_to_end(&mut bytes)
            .and_then(|_| io::copy(&mut pipe, &mut io::sink()))
            .map(|_| bytes);
        let _ = sender.send(result);
    });
    receiver
}

fn received(receiver: &mpsc::Receiver<io::Result<Vec<u8>>>) -> io::Result<Option<Vec<u8>>> {
    match receiver.try_recv() {
        Ok(result) => result.map(Some),
        Err(mpsc::TryRecvError::Empty) => Ok(None),
        Err(mpsc::TryRecvError::Disconnected) => Err(io::ErrorKind::BrokenPipe.into()),
    }
}
