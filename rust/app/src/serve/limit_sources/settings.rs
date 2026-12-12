use super::{REDACTED, REFRESH, URL_SAFE_NO_PAD, Value, fs, json, nonempty, valid_url};
use base64::Engine;
use std::{
    io,
    path::{Path, PathBuf},
};

pub(in crate::serve) fn lock() -> std::sync::MutexGuard<'static, ()> {
    REFRESH.lock().unwrap_or_else(|error| error.into_inner())
}

pub(super) fn secret_path(dir: &Path, id: &str) -> PathBuf {
    let name = URL_SAFE_NO_PAD.encode(id);
    dir.join("secrets")
        .join(format!("usage-limit-source-{name}.bin"))
}

#[derive(Default)]
pub(in crate::serve) struct SecretChanges(Vec<(PathBuf, Option<String>)>);

impl SecretChanges {
    pub(in crate::serve) fn stage(&mut self, path: PathBuf, value: Option<String>) {
        if let Some((_, pending)) = self.0.iter_mut().find(|(candidate, _)| candidate == &path) {
            *pending = value;
        } else {
            self.0.push((path, value));
        }
    }

    pub(in crate::serve) fn contains_case_alias(&self, path: &Path) -> bool {
        self.0.iter().any(|(other, _)| {
            other.as_os_str() != path.as_os_str()
                && other.as_os_str().eq_ignore_ascii_case(path.as_os_str())
        })
    }

    pub(in crate::serve) fn patch(
        &mut self,
        dir: &Path,
        saved: &mut Value,
        patch: &Value,
    ) -> Option<()> {
        let sources = saved
            .as_object_mut()?
            .entry("usageLimitSources")
            .or_insert_with(|| json!({}))
            .as_object_mut()?;
        for (id, entry) in patch.as_object()? {
            if id.is_empty() || id.len() > 128 {
                return None;
            }
            let path = secret_path(dir, id);
            if entry.is_null() {
                sources.remove(id);
                self.0.push((path, None));
                continue;
            }
            let kind = entry["kind"].as_str()?;
            if !matches!(kind, "http" | "cliproxy") {
                return None;
            }
            let raw_url = nonempty(&entry["url"])?;
            let url = valid_url(raw_url)?;
            let mut next = json!({"kind":kind,"url":raw_url,
                "enabled":match entry.get("enabled") { Some(value) => value.as_bool()?, None => true }});
            if let Some(label) = entry.get("label") {
                next["label"] = nonempty(label)?.into();
            }
            let previous = sources.get(id);
            let old_key = previous.and_then(|source| source.get("managementKey"));
            let had_key = old_key.is_some_and(|key| key.is_object() || nonempty(key).is_some());
            let same_destination = previous.is_some_and(|source| {
                source["kind"] == kind
                    && nonempty(&source["url"])
                        .and_then(valid_url)
                        .is_some_and(|old| old == url)
            });
            let raw_key = entry
                .get("managementKey")
                .map_or(Some(""), Value::as_str)?
                .trim();
            if raw_key.is_empty() {
                next["managementKey"] = "".into();
                self.0.push((path, None));
            } else {
                // A redacted echo or a partially committed rotation must never move a key to a new endpoint.
                if had_key && !same_destination {
                    return None;
                }
                if raw_key == REDACTED {
                    next["managementKey"] = old_key.filter(|_| had_key)?.clone();
                } else {
                    if raw_key
                        .bytes()
                        .any(|byte| byte.is_ascii_control() || !byte.is_ascii())
                    {
                        return None;
                    }
                    next["managementKey"] = REDACTED.into();
                    self.0.push((path, Some(raw_key.to_owned())));
                }
            }
            sources.insert(id.clone(), next);
        }
        Some(())
    }

    pub(in crate::serve) fn commit(self, target: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut writes = Vec::new();
        let result = (|| {
            for (path, token) in self.0 {
                if token.is_some() {
                    fs::create_dir_all(path.parent().unwrap())?;
                }
                // tempfile's Windows rename needs a verbatim path for long Node slot names.
                let path = if cfg!(windows) {
                    match fs::canonicalize(path.parent().unwrap()) {
                        Ok(parent) => parent.join(path.file_name().unwrap()),
                        Err(error)
                            if error.kind() == io::ErrorKind::NotFound && token.is_none() =>
                        {
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    path
                };
                let previous = match fs::read(&path) {
                    Ok(bytes) => Some(bytes),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error),
                };
                if let Some(token) = token {
                    crate::theme_cli::atomic(&path, token.as_bytes())?;
                } else if previous.is_some() {
                    fs::remove_file(&path)?;
                } else {
                    continue;
                }
                writes.push((path, previous));
            }
            crate::theme_cli::atomic(target, bytes)
        })();
        if result.is_err() {
            for (path, previous) in writes.into_iter().rev() {
                if let Some(bytes) = previous {
                    let _ = crate::theme_cli::atomic(&path, &bytes);
                } else {
                    let _ = fs::remove_file(path);
                }
            }
        }
        result
    }
}
