//! Node's version advisory (`enrichProviderSnapshotWithVersionAdvisory`) for the npm-published
//! providers, resolved as for an install no updater owns: the configured `npm view` when npm is
//! on the instance PATH, else the public registry. No update action is offered yet, so
//! `canUpdate` stays false.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

const FOUND_TTL: Duration = Duration::from_secs(60 * 60);
const MISSING_TTL: Duration = Duration::from_secs(60);
const FETCH_TIMEOUT: Duration = Duration::from_secs(4);
pub(super) const REGISTRY: &str = "https://registry.npmjs.org";

/// `npmPackageName` of the drivers whose maintenance Node resolves from their npm package.
pub(super) fn package(driver: &str) -> Option<&'static str> {
    match driver {
        "codex" => Some("@openai/codex"),
        "claudeAgent" => Some("@anthropic-ai/claude-code"),
        _ => None,
    }
}

/// What a lookup found for one instance, kept until its next probe.
#[derive(Clone)]
pub(super) struct Latest {
    pub(super) version: Option<String>,
    pub(super) checked_at: String,
    pub(super) install_path: Option<String>,
}

struct Cached {
    version: Option<String>,
    at: Instant,
}

#[derive(Default)]
struct Cache {
    entries: BTreeMap<String, Cached>,
    last_known: BTreeMap<String, String>,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);
/// One lookup at a time, so two instances of a provider share an answer instead of racing npm.
static LOOKUP: Mutex<()> = Mutex::new(());

/// `ProviderLatestVersions.cached` with `fallbackToStale`: a found version is kept for an hour,
/// a miss for a minute, and a miss falls back to the last version found.
pub(super) fn cached(key: &str, lookup: impl FnOnce() -> Option<String>) -> Option<String> {
    let _serial = LOOKUP.lock().unwrap_or_else(|error| error.into_inner());
    let fresh = |cache: &Cache| {
        cache.entries.get(key).and_then(|entry| {
            let ttl = if entry.version.is_some() {
                FOUND_TTL
            } else {
                MISSING_TTL
            };
            (entry.at.elapsed() < ttl).then(|| entry.version.clone())
        })
    };
    let stale = |cache: &Cache| cache.last_known.get(key).cloned();
    {
        let cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(version) = fresh(&cache) {
            return version.or_else(|| stale(&cache));
        }
    }
    let version = lookup();
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    cache.entries.insert(
        key.to_owned(),
        Cached {
            version: version.clone(),
            at: Instant::now(),
        },
    );
    match version {
        Some(version) => {
            cache.last_known.insert(key.to_owned(), version.clone());
            Some(version)
        }
        None => stale(&cache),
    }
}

/// A lookup that a failure does not answer from the last version found, as Node's update
/// verification (`fallbackToStale: false`).
pub(super) fn cached_fresh(key: &str, lookup: impl FnOnce() -> Option<String>) -> Option<String> {
    let _serial = LOOKUP.lock().unwrap_or_else(|error| error.into_inner());
    let version = lookup();
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    cache.entries.insert(
        key.to_owned(),
        Cached {
            version: version.clone(),
            at: Instant::now(),
        },
    );
    if let Some(version) = &version {
        cache.last_known.insert(key.to_owned(), version.clone());
    }
    version
}

pub(super) fn invalidate(key: &str) {
    CACHE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entries
        .remove(key);
}

/// Node's `fetchNpmLatestVersion` from `registry`.
pub(super) fn registry_latest(registry: &str, package: &str) -> Option<String> {
    fetch(
        registry,
        &percent_encoding::utf8_percent_encode(package, URI_COMPONENT).to_string(),
    )
}

/// `resolveLatestProviderVersion` for a manual install: npm owns registry, scoped auth and proxy
/// configuration when it is on PATH, and its failure does not retry the public registry.
pub(super) fn latest(
    dir: &Path,
    package: &str,
    environment: &[(String, String)],
    registry: &str,
) -> Option<String> {
    let encoded = percent_encoding::utf8_percent_encode(package, URI_COMPONENT).to_string();
    match npm(environment) {
        Some(npm) => {
            let key = format!("configured-npm\0{}\0{package}", npm.display());
            // A cache only this server writes to, apart from the user's (Node's `npmCacheDir`).
            let cache = dir
                .parent()
                .unwrap_or(dir)
                .join("caches")
                .join("npm")
                .join(&encoded);
            cached(&key, || npm_view(&npm, package, environment, &cache))
        }
        None => {
            // npm's own registry setting, when one is set without npm (Node always asks npmjs.org).
            let configured = ["npm_config_registry", "NPM_CONFIG_REGISTRY"]
                .iter()
                .find_map(|name| {
                    super::environment_value(environment, name).or_else(|| env::var(name).ok())
                });
            let registry = configured
                .as_deref()
                .unwrap_or(registry)
                .trim_end_matches('/');
            cached(&format!("{registry}\0{package}"), || {
                fetch(registry, &encoded)
            })
        }
    }
}

/// `encodeURIComponent`.
const URI_COMPONENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

pub(super) fn npm(environment: &[(String, String)]) -> Option<PathBuf> {
    let path = crate::provider_run::instance_path(environment)
        .map(Into::into)
        .or_else(|| env::var_os("PATH"))?;
    let names: &[&str] = if cfg!(windows) {
        &["npm.cmd", "npm.exe"]
    } else {
        &["npm"]
    };
    env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .find_map(|directory| {
            names
                .iter()
                .map(|name| directory.join(name))
                .find(|path| path.is_file())
        })
}

fn npm_view(
    npm: &Path,
    package: &str,
    environment: &[(String, String)],
    cache: &Path,
) -> Option<String> {
    let output = Command::new(npm)
        .args([
            "view",
            "--global",
            "--json",
            &format!("{package}@latest"),
            "version",
        ])
        .envs(environment.iter().map(|(key, value)| (key, value)))
        .env("npm_config_cache", cache)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    match serde_json::from_slice(&output.stdout).ok()? {
        Value::String(version) => non_empty(version),
        Value::Array(versions) => non_empty(versions.first()?.as_str()?.to_owned()),
        _ => None,
    }
}

fn fetch(registry: &str, encoded: &str) -> Option<String> {
    let body: Value = ureq::AgentBuilder::new()
        .timeout(FETCH_TIMEOUT)
        .build()
        .get(&format!("{registry}/{encoded}/latest"))
        .set("accept", "application/json")
        .call()
        .ok()?
        .into_string()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())?;
    non_empty(body["version"].as_str()?.to_owned())
}

fn non_empty(text: String) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// `createProviderVersionAdvisory` for an install no updater owns. `latest` is absent when no
/// lookup ran: the setting is off, or the probe found no installed version.
pub(super) fn advisory(current: Option<&str>, latest: Option<&Latest>, checked_at: &str) -> Value {
    let latest_version = latest.and_then(|latest| latest.version.as_deref());
    let behind = current
        .zip(latest_version)
        .is_some_and(|(current, latest)| {
            match (
                super::semver::semver(current),
                super::semver::semver(latest),
            ) {
                (Some(current), Some(latest)) => current < latest,
                _ => current < latest,
            }
        });
    let status = match (current, latest_version) {
        (Some(_), Some(_)) if behind => "behind_latest",
        (Some(_), Some(_)) => "current",
        _ => "unknown",
    };
    let message = behind.then(|| match latest.and_then(|latest| latest.install_path.as_deref()) {
        Some(path) => format!(
            "Version {} is out. Appz Studio runs {path}; update it with the app or tool that installed it.",
            latest_version.unwrap_or_default()
        ),
        None => format!(
            "Version {} is out. Update it with the app or tool that installed it.",
            latest_version.unwrap_or_default()
        ),
    });
    json!({
        "status": status,
        "currentVersion": current,
        "latestVersion": latest_version,
        "updateCommand": null,
        "canUpdate": false,
        "canInstallVersion": false,
        "checkedAt": latest.map_or(checked_at, |latest| latest.checked_at.as_str()),
        "message": message,
    })
}

/// `resolveProviderCompatibility` over the bundled manifest: how the policy for this release
/// rates `version` of `driver`, or `None` when no policy covers the driver.
pub(crate) fn compatibility(driver: &str, version: Option<&str>) -> Option<Value> {
    use super::semver::satisfies_range;
    let manifest: Value = serde_json::from_str(crate::provider_jobs::MODEL_MANIFEST).ok()?;
    let policy = manifest["compatibility"]
        .as_array()?
        .iter()
        .find(|policy| {
            policy["driver"] == driver
                && policy["t3CodeRange"]
                    .as_str()
                    .is_some_and(|range| satisfies_range(env!("CARGO_PKG_VERSION"), range))
        })?;
    let unprefixed = version.map(|version| version.strip_prefix('v').unwrap_or(version));
    // Without a pattern, build hashes, revisions and prereleases stay unknown.
    let stable = unprefixed.map(|unprefixed| {
        policy["versionPattern"]
            .as_str()
            .and_then(|pattern| regex::Regex::new(pattern).ok())
            .and_then(|pattern| Some(pattern.captures(unprefixed)?.get(1)?.as_str().to_owned()))
            .filter(|stable| !stable.is_empty())
            .unwrap_or_else(|| unprefixed.to_owned())
    });
    let plain = |text: &str| {
        let parts: Vec<_> = text.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    };
    let status = stable
        .filter(|stable| plain(stable))
        .and_then(|stable| {
            policy["ranges"].as_array()?.iter().find(|entry| {
                entry["range"]
                    .as_str()
                    .is_some_and(|range| satisfies_range(&stable, range))
            })?["status"]
                .as_str()
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".into());
    let message = match status.as_str() {
        "broken" => {
            Some("This provider version is known to be incompatible with this Appz Studio release.")
        }
        "unsupported" => Some(
            "This provider version is outside the supported range for this Appz Studio release.",
        ),
        "graceful" => {
            Some("This provider version has limited compatibility with this Appz Studio release.")
        }
        _ => None,
    };
    let recommended_version = policy["recommendedVersion"].as_str();
    let recommended_range = policy["recommendedRange"].as_str();
    let message = match (message, recommended_version.or(recommended_range)) {
        (Some(message), Some(recommendation)) => Some(format!("{message} Use {recommendation}.")),
        (message, _) => message.map(str::to_owned),
    };
    Some(json!({
        "status": status, "message": message,
        "recommendedVersion": recommended_version, "recommendedRange": recommended_range,
    }))
}

/// `applyProviderCompatibility`: an enabled, installed entry gets the rating of its version and
/// of the latest release its version advisory found.
pub(super) fn apply_compatibility(entry: &mut serde_json::Map<String, Value>) {
    entry.remove("compatibilityAdvisory");
    if entry.get("enabled") != Some(&Value::Bool(true))
        || entry.get("installed") != Some(&Value::Bool(true))
    {
        return;
    }
    let driver = entry
        .get("driver")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(mut advisory) = compatibility(driver, entry.get("version").and_then(Value::as_str))
    else {
        return;
    };
    let latest = entry
        .get("versionAdvisory")
        .and_then(|advisory| advisory["latestVersion"].as_str());
    if let Some(latest) = latest.and_then(|latest| compatibility(driver, Some(latest))) {
        advisory["latestVersionStatus"] = latest["status"].clone();
    }
    entry.insert("compatibilityAdvisory".into(), advisory);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    /// A registry answering every request with `version`, and the paths it was asked for.
    fn registry(version: &'static str) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let served = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 2048];
            let read = stream.read(&mut request).unwrap();
            let line = String::from_utf8_lossy(&request[..read])
                .lines()
                .next()
                .unwrap()
                .to_owned();
            let body = format!(r#"{{"version":"{version}"}}"#);
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
            vec![line]
        });
        (base, served)
    }

    #[test]
    fn without_npm_the_registry_answers_and_the_answer_is_cached() {
        let dir = tempfile::tempdir().unwrap();
        let (base, served) = registry("9.9.9");
        let environment = [
            ("PATH".to_owned(), dir.path().display().to_string()),
            ("npm_config_registry".to_owned(), format!("{base}/")),
        ];
        let package = "@fixture/registry-only";
        // npm's registry setting wins over the default, which is never asked.
        let unused = "http://127.0.0.1:9";
        assert_eq!(
            latest(dir.path(), package, &environment, unused).as_deref(),
            Some("9.9.9")
        );
        assert_eq!(
            served.join().unwrap(),
            ["GET /%40fixture%2Fregistry-only/latest HTTP/1.1"]
        );
        // Nothing listens any more: the hour-long cache answers.
        assert_eq!(
            latest(dir.path(), package, &environment, unused).as_deref(),
            Some("9.9.9")
        );
    }

    #[test]
    fn npm_on_path_answers_with_its_own_cache_and_a_miss_keeps_the_last_answer() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("userdata");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let answer = dir.path().join("answer");
        let log = dir.path().join("log");
        std::fs::write(&answer, "\"2.0.0\"").unwrap();
        #[cfg(windows)]
        std::fs::write(
            bin.join("npm.cmd"),
            format!(
                "@echo off\r\necho %* %npm_config_cache%>>\"{}\"\r\ntype \"{}\"\r\n",
                log.display(),
                answer.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            let script = bin.join("npm");
            // PATH holds only `bin`, so the script uses shell builtins alone.
            std::fs::write(&script, format!(
                "#!/bin/sh\necho \"$* $npm_config_cache\" >> '{}'\nIFS= read -r answer < '{}'\nprintf '%s' \"$answer\"\n",
                log.display(), answer.display())).unwrap();
            let mut permissions = std::fs::metadata(&script).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
            std::fs::set_permissions(&script, permissions).unwrap();
        }
        let environment = [("PATH".to_owned(), bin.display().to_string())];
        let package = "@fixture/npm-owned";
        // No registry listens here, so only npm can answer.
        let base = "http://127.0.0.1:9";
        assert_eq!(
            latest(&state, package, &environment, base).as_deref(),
            Some("2.0.0")
        );
        let logged = std::fs::read_to_string(&log).unwrap();
        assert!(
            logged.starts_with("view --global --json @fixture/npm-owned@latest version"),
            "{logged}"
        );
        assert!(
            logged.trim_end().ends_with(
                &dir.path()
                    .join("caches")
                    .join("npm")
                    .join("%40fixture%2Fnpm-owned")
                    .display()
                    .to_string()
            ),
            "{logged}"
        );

        // A failed lookup after the cache expires reports the last version found.
        std::fs::write(&answer, "").unwrap();
        CACHE.lock().unwrap().entries.clear();
        assert_eq!(
            latest(&state, package, &environment, base).as_deref(),
            Some("2.0.0")
        );
    }

    #[test]
    fn the_advisory_compares_versions_and_names_the_install() {
        let found = |version: &str| Latest {
            version: Some(version.into()),
            checked_at: "later".into(),
            install_path: Some("/opt/claude".into()),
        };
        let behind = advisory(Some("1.2.3"), Some(&found("1.10.0")), "probe");
        assert_eq!(behind["status"], "behind_latest");
        assert_eq!(behind["latestVersion"], "1.10.0");
        assert_eq!(behind["checkedAt"], "later");
        assert_eq!(behind["canUpdate"], false);
        assert_eq!(
            behind["message"],
            "Version 1.10.0 is out. Appz Studio runs /opt/claude; update it with the app or tool that installed it."
        );
        let current = advisory(Some("1.10.0"), Some(&found("1.10.0")), "probe");
        assert_eq!(
            (current["status"].as_str(), &current["message"]),
            (Some("current"), &Value::Null)
        );
        // Update checks off or no installed version: nothing was looked up.
        let off = advisory(Some("1.2.3"), None, "probe");
        assert_eq!(
            (
                off["status"].as_str(),
                &off["latestVersion"],
                off["checkedAt"].as_str()
            ),
            (Some("unknown"), &Value::Null, Some("probe"))
        );
    }

    #[test]
    fn compatibility_rates_the_version_and_the_latest_release() {
        let rated = compatibility("antigravity", Some("1.4.5")).unwrap();
        assert_eq!(rated["status"], "broken");
        assert!(
            rated["message"]
                .as_str()
                .unwrap()
                .starts_with("This provider version is known to be incompatible")
        );
        assert_eq!(
            compatibility("antigravity", Some("not-a-version")).unwrap()["status"],
            "unknown"
        );
        assert_eq!(compatibility("no-such-driver", Some("1.0.0")), None);

        let mut entry = serde_json::json!({"driver":"antigravity","enabled":true,"installed":true,"version":"1.4.5",
            "versionAdvisory":{"latestVersion":"1.4.5"}}).as_object().unwrap().clone();
        apply_compatibility(&mut entry);
        assert_eq!(
            entry["compatibilityAdvisory"]["latestVersionStatus"],
            "broken"
        );
        entry.insert("installed".into(), false.into());
        apply_compatibility(&mut entry);
        assert!(!entry.contains_key("compatibilityAdvisory"));
    }
}
