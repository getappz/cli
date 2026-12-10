use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

pub(crate) struct Launch {
    pub executable: PathBuf,
    pub environment: Vec<(String, String)>,
    pub config: Value,
    pub args: Vec<String>,
    pi_entry: Option<PathBuf>,
}

impl Launch {
    pub(crate) fn new(
        dir: &Path,
        id: &str,
        driver: &str,
        instance: &Value,
    ) -> Result<Self, String> {
        let mut environment = Vec::new();
        if !instance["environment"].is_null() {
            for row in instance["environment"]
                .as_array()
                .ok_or("Invalid title provider environment")?
            {
                let name = row["name"]
                    .as_str()
                    .filter(|name| {
                        name.len() <= 128
                            && name
                                .as_bytes()
                                .first()
                                .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
                            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                    })
                    .ok_or("Invalid title provider environment name")?;
                if super::title_forbidden_env(name) {
                    continue;
                }
                if row.get("secret").is_some() {
                    return Err("Title provider environment secret reference is unavailable".into());
                }
                let value = if row["sensitive"] == true && row["valueRedacted"] == true {
                    let slot = format!(
                        "provider-env-{}-{}",
                        URL_SAFE_NO_PAD.encode(id),
                        URL_SAFE_NO_PAD.encode(name)
                    );
                    stored_secret(dir, &slot)?
                } else {
                    row["value"]
                        .as_str()
                        .ok_or("Invalid title provider environment value")?
                        .to_owned()
                };
                if value.contains('\0') {
                    return Err("Invalid title provider environment value".into());
                }
                let name = if cfg!(windows) {
                    name.to_ascii_uppercase()
                } else {
                    name.into()
                };
                environment.push((name, value));
            }
        }
        let mut config = instance["config"].clone();
        let field = match driver {
            "opencode" => Some("serverPassword"),
            "antigravity" => Some("apiKey"),
            _ => None,
        };
        if let Some(field) = field {
            if config[field].is_object() {
                return Err("Title provider configuration secret reference is unavailable".into());
            }
            if config[field] == "••••••" {
                let slot = [id, driver, field]
                    .map(|value| URL_SAFE_NO_PAD.encode(value))
                    .join("-");
                config[field] = stored_secret(dir, &format!("provider-config-{slot}"))?.into();
            }
        }
        Ok(Self {
            executable: PathBuf::new(),
            environment,
            config,
            args: Vec::new(),
            pi_entry: None,
        })
    }

    pub(crate) fn path_candidate(&self, name: &Path) -> Result<PathBuf, String> {
        self.path_candidate_with_fallback(name, None)
    }

    fn path_candidate_with_fallback(
        &self,
        name: &Path,
        fallback: Option<&Path>,
    ) -> Result<PathBuf, String> {
        let Some((_, path)) = self.environment.iter().rev().find(|(key, _)| key == "PATH") else {
            return Ok(name.to_owned());
        };
        if name.is_absolute() || name.components().count() != 1 {
            return Ok(name.to_owned());
        }
        let mut name = name.to_owned();
        if cfg!(windows) && name.extension().is_none() {
            name.set_extension("exe");
        }
        env::split_paths(path)
            .filter(|path| path.is_absolute())
            .flat_map(|path| {
                std::iter::once(path.join(&name)).chain(fallback.map(|name| path.join(name)))
            })
            .find(|path| path.is_file())
            .ok_or_else(|| "Title provider executable was not found on the instance PATH".into())
    }

    pub(crate) fn binary(&self, name: &Path) -> Result<PathBuf, String> {
        super::binary(&self.path_candidate(name)?)
            .map_err(|_| "Title provider executable is unavailable".into())
    }

    pub(crate) fn configure_pi(&mut self, name: &Path) -> Result<(), String> {
        #[cfg(windows)]
        {
            let default = name.as_os_str().eq_ignore_ascii_case("pi");
            let shim_name = Path::new("pi.cmd");
            let candidate =
                self.path_candidate_with_fallback(name, default.then_some(shim_name))?;
            let explicit_shim = candidate
                .file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case("pi.cmd"));
            if !explicit_shim && let Ok(binary) = super::binary(&candidate) {
                self.executable = binary;
                return Ok(());
            }
            let shim = if candidate.is_absolute() && explicit_shim && candidate.is_file() {
                Some(candidate)
            } else if !candidate.is_absolute()
                && (default || candidate.as_os_str().eq_ignore_ascii_case("pi.cmd"))
            {
                env::split_paths(&env::var_os("PATH").unwrap_or_default())
                    .filter(|dir| dir.is_absolute())
                    .map(|dir| dir.join(shim_name))
                    .find(|file| file.is_file())
            } else {
                None
            }
            .ok_or("Pi title executable is unavailable")?;
            // Resolve the npm entry point directly so no batch file is interpreted.
            let modules = shim.with_file_name("node_modules");
            let entry = ["@earendil-works", "@mariozechner"]
                .into_iter()
                .map(|scope| modules.join(scope).join("pi-coding-agent/dist/cli.js"))
                .find(|entry| entry.is_file())
                .ok_or("Could not find the Pi npm launcher")?;
            self.executable = self.binary(Path::new("node"))?;
            self.pi_entry = Some(entry);
        }
        #[cfg(not(windows))]
        {
            self.executable = self.binary(name)?;
        }
        Ok(())
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = super::title_command(&self.executable, &self.environment);
        if let Some(entry) = &self.pi_entry {
            command.arg(entry);
        }
        command
    }
}

// shortcut: external references require #224's private resolver.
fn stored_secret(dir: &Path, slot: &str) -> Result<String, String> {
    let directory = dir.join("secrets");
    let name = format!("{slot}.bin");
    let legacy = directory.join(format!(
        "provider-{:x}.bin",
        Sha256::digest(slot.as_bytes())
    ));
    // Encoded slots are case-sensitive, even on Windows.
    let canonical = directory.join(&name);
    let path = if cfg!(windows)
        && !fs::read_dir(&directory).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.file_name() == name.as_str())
        }) {
        legacy.clone()
    } else {
        canonical
    };
    fs::read_to_string(path)
        .or_else(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                fs::read_to_string(legacy)
            } else {
                Err(error)
            }
        })
        .ok()
        .filter(|secret| !secret.is_empty() && !secret.contains('\0'))
        .ok_or_else(|| "Stored title provider secret is unavailable".into())
}
