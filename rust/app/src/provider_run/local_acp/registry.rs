//! Resolve official ACP Registry distributions, then use the shared ACP client.
use super::super::{self as provider_run, Turn};
use regex::Regex;
use serde_json::Value;
use std::{fs::File, io::Read, path::Path, process::Command, sync::LazyLock, time::Duration};

mod install;
pub(crate) use install::extract as extract_release_archive;

pub(crate) const INDEX_URL: &str =
    "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";
const MAX_INDEX: u64 = 8 * 1024 * 1024;

/// The cached index the catalog writes and launches read.
pub(crate) fn index_cache(base: &Path) -> std::path::PathBuf {
    base.join("caches/acp-registry/registry.json")
}

/// This host's binary target, then the targets it can also run (Windows on ARM emulates x86_64).
pub(crate) fn binary_targets() -> Vec<String> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let libc = if cfg!(all(target_os = "linux", target_env = "musl")) {
        "-musl"
    } else {
        ""
    };
    let target = format!("{os}-{}{libc}", std::env::consts::ARCH);
    if target == "windows-aarch64" {
        vec![target, "windows-x86_64".into()]
    } else {
        vec![target]
    }
}

/// Whether the runner for an `npx` or `uvx` distribution can be found.
pub(crate) fn runner_available(kind: &str, environment: &[(String, String)]) -> bool {
    package_runner(kind, environment).is_ok()
}

/// Installs the agent's distribution the way a launch would, without starting it: a binary is
/// downloaded and verified into the tools directory; a package needs only its runner. Returns
/// the distribution used.
pub(crate) fn prepare(
    base: &Path,
    agent_id: &str,
    index: &Value,
    environment: &[(String, String)],
    active: &impl Fn() -> bool,
) -> Result<&'static str, String> {
    let config = serde_json::json!({"agentId":agent_id,"distribution":"auto"});
    resolve(base, &config, index, Path::new(""), environment, active).map(|(kind, _)| kind)
}
static COMPONENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._+-]{0,127}$").unwrap());
static PINNED_PACKAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:@[a-z0-9][a-z0-9._-]*/)?[a-z0-9][a-z0-9._-]*(?:@|==)v?[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$").unwrap()
});

pub(super) fn command(
    base: &Path,
    config: &Value,
    turn: &Turn,
    active: &impl Fn() -> bool,
) -> Result<Command, String> {
    let index = match File::open(index_cache(base)) {
        Ok(file) => read_index(file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let response = ureq::AgentBuilder::new()
                .redirects(0)
                .timeout(Duration::from_secs(15))
                .build()
                .get(INDEX_URL)
                .call()
                .map_err(|_| "Could not fetch the official ACP Registry index")?;
            read_index(response.into_reader())
        }
        Err(_) => Err("Could not open the cached ACP Registry index".into()),
    }?;
    resolve(
        base,
        config,
        &index,
        &turn.executable,
        &turn.environment,
        active,
    )
    .map(|(_, command)| command)
}

pub(crate) fn read_index(reader: impl Read) -> Result<Value, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_INDEX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read the ACP Registry index")?;
    if bytes.len() as u64 > MAX_INDEX {
        return Err("ACP Registry index is too large".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "Invalid ACP Registry index".into())
}

fn resolve(
    base: &Path,
    config: &Value,
    index: &Value,
    override_path: &Path,
    environment: &[(String, String)],
    active: &impl Fn() -> bool,
) -> Result<(&'static str, Command), String> {
    let id = config["agentId"]
        .as_str()
        .map(str::trim)
        .filter(|id| COMPONENT.is_match(id))
        .ok_or("Invalid ACP Registry agent ID")?;
    let agent = index["agents"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|agent| agent["id"] == id)
        .ok_or("ACP Registry agent was not found")?;
    let version = agent["version"]
        .as_str()
        .filter(|version| COMPONENT.is_match(version))
        .ok_or("Invalid ACP Registry agent version")?;
    let dist = &agent["distribution"];
    let targets = binary_targets();
    let binary_target = targets
        .iter()
        .find(|target| !dist["binary"][target.as_str()].is_null())
        .unwrap_or(&targets[0])
        .as_str();
    let preference = config["distribution"].as_str().unwrap_or("auto");
    let available = [
        ("binary", &dist["binary"][binary_target]),
        ("npx", &dist["npx"]),
        ("uvx", &dist["uvx"]),
    ];
    for (kind, entry) in available {
        if !entry.is_object() || (preference != "auto" && preference != kind) {
            continue;
        }
        let mut command = if !override_path.as_os_str().is_empty() {
            Command::new(provider_run::binary(override_path)?)
        } else if kind == "binary" {
            let root = base
                .join("tools")
                .join(id)
                .join(version)
                .join(binary_target);
            let relative = entry["cmd"]
                .as_str()
                .and_then(|path| install::checked_path(Path::new(path)))
                .filter(|path| !path.as_os_str().is_empty())
                .ok_or("Invalid ACP Registry executable path")?;
            if !root.join(&relative).is_file() {
                if let Err(error) = install::install(&root, &relative, entry, active) {
                    if preference != "auto"
                        || error == provider_run::CANCELED
                        || (!dist["npx"].is_object() && !dist["uvx"].is_object())
                    {
                        return Err(error);
                    }
                    continue;
                }
            }
            let root = root
                .canonicalize()
                .map_err(|_| "Invalid ACP Registry installation")?;
            let path = root
                .join(relative)
                .canonicalize()
                .map_err(|_| "ACP Registry executable is unavailable")?;
            if !path.starts_with(&root) {
                return Err("ACP Registry executable escapes its installation directory".into());
            }
            Command::new(provider_run::binary(&path)?)
        } else {
            let package = entry["package"]
                .as_str()
                .filter(|package| {
                    package.len() <= 256
                        && PINNED_PACKAGE.is_match(package)
                        && if kind == "npx" {
                            !package.contains("==")
                        } else {
                            !package.starts_with('@')
                        }
                })
                .ok_or("ACP Registry requires an exact package version")?;
            let Ok(mut runner) = package_runner(kind, environment) else {
                continue;
            };
            if kind == "npx" {
                runner.args(["--yes", "--", package]);
            } else {
                runner.arg(package.replace("==", "@"));
            }
            runner
        };
        command.args(super::command_args(entry.get("args"))?);
        for (name, value) in entry["env"].as_object().into_iter().flatten() {
            let mut chars = name.bytes();
            if !chars
                .next()
                .is_some_and(|ch| ch == b'_' || ch.is_ascii_alphabetic())
                || !chars.all(|ch| ch == b'_' || ch.is_ascii_alphanumeric())
            {
                return Err("Invalid ACP Registry environment name".into());
            }
            let value = value
                .as_str()
                .filter(|value| !value.contains('\0'))
                .ok_or("Invalid ACP Registry environment value")?;
            command.env(name, value);
        }
        return Ok((kind, command));
    }
    Err("No installed ACP Registry binary or compatible package runner was found".into())
}

fn package_runner(kind: &str, environment: &[(String, String)]) -> Result<Command, String> {
    let binary = |name: &str| {
        let path = provider_run::binary_on_instance_path(
            provider_run::Provider::LocalAcp,
            name.into(),
            environment,
        )?;
        provider_run::binary(&path)
    };
    if cfg!(windows) && kind == "npx" {
        // The Node distribution ships a cmd shim. Invoke its JS entry point directly.
        let node = binary("node")?;
        let entry = node
            .with_file_name("node_modules")
            .join("npm/bin/npx-cli.js");
        if !entry.is_file() {
            return Err("Could not find the npx launcher".into());
        }
        let mut command = Command::new(node);
        command.arg(entry);
        return Ok(command);
    }
    binary(kind).map(Command::new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_unpinned_and_option_like_registry_packages() {
        let config = json!({"agentId":"fixture","distribution":"npx"});
        for package in [
            "@scope/fixture@latest",
            "--malicious@1.2.3",
            "https://host/repo@1.2.3",
        ] {
            let index = json!({"agents":[{"id":"fixture","version":"1.2.3",
                "distribution":{"npx":{"package":package}}}]});
            let error = resolve(Path::new("."), &config, &index, Path::new(""), &[], &|| {
                true
            })
            .unwrap_err();
            assert_eq!(error, "ACP Registry requires an exact package version");
        }
    }
}
#[test]
fn registry_archive_paths_are_platform_independently_safe() {
    for path in [
        "../escape",
        "bin/../agent",
        "C:/agent",
        "bin\\agent",
        "bin/agent:alt",
        "bin/CON.exe",
        "bin/CONOUT$",
        "bin/agent.",
    ] {
        assert!(install::checked_path(Path::new(path)).is_none(), "{path}");
    }
    assert_eq!(
        install::checked_path(Path::new("./bin/agent")).unwrap(),
        Path::new("bin/agent")
    );
}
