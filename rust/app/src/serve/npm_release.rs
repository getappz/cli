//! `server.getNpmRelease`: a port of the Node server's apps/server/src/cloud/npmRelease.ts.
use super::editors::{self, Ran};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(15);
const OUTPUT_LIMIT: usize = 256 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(60);
const CACHE_CAPACITY: usize = 32;

type Lookup = Arc<OnceLock<(Instant, Result<Value, &'static str>)>>;

/// The release, `null` when the registry has none, or `Err(Value::Null)` for a payload Node would
/// not decode.
pub(super) fn get(payload: &Value) -> Result<Value, Value> {
    static CACHE: Mutex<Vec<(String, Lookup)>> = Mutex::new(Vec::new());
    let spec = payload["spec"].as_str().filter(|spec| is_spec(spec));
    let spec = spec.ok_or(Value::Null)?;
    let entry = {
        let mut cache = CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.retain(|(_, entry)| entry.get().is_none_or(|(at, _)| at.elapsed() < CACHE_TTL));
        match cache.iter().find(|(cached, _)| cached == spec) {
            Some((_, entry)) => entry.clone(),
            None => {
                if cache.len() >= CACHE_CAPACITY {
                    cache.remove(0);
                }
                let entry = Lookup::default();
                cache.push((spec.to_owned(), entry.clone()));
                entry
            }
        }
    };
    let (_, result) = entry.get_or_init(|| {
        let result = lookup(spec);
        (Instant::now(), result)
    });
    result
        .clone()
        .map_err(|reason| json!({"_tag": "ServerNpmReleaseError", "reason": reason}))
}

fn is_version(text: &str) -> bool {
    let (core, tag) = match text.split_once('-') {
        Some((core, tag)) => (core, Some(tag)),
        None => (text, None),
    };
    core.split('.').count() == 3
        && core
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        && tag.is_none_or(|tag| {
            !tag.is_empty()
                && tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        })
}

fn is_spec(spec: &str) -> bool {
    spec.len() <= 64 && (spec == "latest" || spec == "nightly" || is_version(spec))
}

fn lookup(spec: &str) -> Result<Value, &'static str> {
    // npm loads the whole package history per lookup, so a burst of specs must not spawn one each.
    static NPM: Mutex<()> = Mutex::new(());
    // Without npm there is no configured registry to honor, so use the public one.
    let Some(npm) = editors::command_path("npm") else {
        return public(spec);
    };
    let _running = NPM.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let package = format!("t3@{spec}");
    // Named fields keep the output small; the full package document grows with every release.
    let args = ["view", "--global", "--json", &package, "version", "t3code"];
    match editors::run(&npm, &args, TIMEOUT) {
        Ran::Done(_, stdout) if stdout.len() > OUTPUT_LIMIT => {
            Err("npm could not complete the lookup.")
        }
        Ran::Done(true, stdout) => release(spec, &stdout),
        Ran::Done(false, stdout) => {
            let output = serde_json::from_str::<Value>(&stdout).unwrap_or_default();
            if output["error"]["code"] == "E404" {
                Ok(Value::Null)
            } else {
                Err("npm could not read release metadata.")
            }
        }
        Ran::TimedOut | Ran::Failed => Err("npm could not complete the lookup."),
    }
}

fn public(spec: &str) -> Result<Value, &'static str> {
    const UNREACHABLE: &str =
        "npm is not installed and the public npm registry could not be reached.";
    let url = format!("https://registry.npmjs.org/t3/{spec}");
    match ureq::get(&url).timeout(TIMEOUT).call() {
        Ok(response) if (200..300).contains(&response.status()) => {
            release(spec, &response.into_string().map_err(|_| UNREACHABLE)?)
        }
        Err(ureq::Error::Status(404, _)) => Ok(Value::Null),
        _ => Err(UNREACHABLE),
    }
}

/// npm prints a manifest, a list of one, or a bare version when there is no `t3code` field.
fn release(spec: &str, json: &str) -> Result<Value, &'static str> {
    let decoded = serde_json::from_str::<Value>(json).unwrap_or_default();
    let manifest = match &decoded {
        Value::Array(items) if items.len() == 1 => &items[0],
        other => other,
    };
    let version = decoded
        .as_str()
        .or_else(|| manifest["version"].as_str())
        .filter(|version| is_version(version))
        .filter(|version| spec == "latest" || spec == "nightly" || *version == spec)
        .ok_or("npm returned invalid release metadata.")?;
    let mut release = json!({"version": version});
    if let Some(migration) = manifest["t3code"]["databaseMigration"].as_i64() {
        release["databaseMigration"] = migration.into();
    }
    Ok(release)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_and_manifests() {
        for spec in ["latest", "nightly", "1.2.3", "1.2.3-nightly.4"] {
            assert!(is_spec(spec), "{spec}");
        }
        for spec in ["", "next", "1.2", "1.2.3-", "1.2.3 ", "1.2.3&calc"] {
            assert!(!is_spec(spec), "{spec}");
        }
        let manifest = r#"[{"version":"1.2.3","t3code":{"databaseMigration":7}}]"#;
        assert_eq!(
            release("1.2.3", manifest),
            Ok(json!({"version": "1.2.3", "databaseMigration": 7}))
        );
        assert!(release("1.2.4", manifest).is_err());
    }
}
