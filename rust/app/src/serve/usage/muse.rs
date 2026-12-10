use super::host_path;
use crate::provider_run::Tree;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

type Probe = Arc<OnceLock<(Instant, Option<PathBuf>)>>;
type Environment = Vec<(String, String)>;
static HOMES: Mutex<VecDeque<(PathBuf, Environment, Probe)>> = Mutex::new(VecDeque::new());

pub(super) enum Home {
    Found(PathBuf),
    Pending(PathBuf),
    Unavailable,
}

fn probe(binary: &Path, environment: Environment) -> Option<PathBuf> {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .envs(environment)
        .args([
            "serve",
            "--disable-shell",
            "--disable-write",
            "--no-session-log",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut tree = Tree::new(&mut command).ok()?;
    let child = tree.child_mut();
    let mut reader = None;
    let result = (|| {
        let stdin = child.stdin.as_mut()?;
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"clientInfo":{"name":"t3_code","title":"Appz Studio","version":"1"},
                          "capabilities":{"requestedCapabilities":[]}}
            })
        )
        .ok()?;
        let stdout = child.stdout.take()?;
        let (send, receive) = mpsc::channel();
        reader = Some(
            thread::Builder::new()
                .spawn(move || {
                    for line in BufReader::new(stdout.take(1024 * 1024))
                        .lines()
                        .map_while(Result::ok)
                    {
                        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if frame["jsonrpc"] == "2.0" && frame["id"] == 1 {
                            let _ = send.send(frame);
                            break;
                        }
                    }
                })
                .ok()?,
        );
        let frame = receive.recv_timeout(Duration::from_secs(5)).ok()?;
        let result = &frame["result"];
        if result["schema"]["version"] != 1 || !result["schema"]["fingerprint"].is_string() {
            return None;
        }
        writeln!(stdin, r#"{{"jsonrpc":"2.0","method":"initialized"}}"#).ok()?;
        let home = Path::new(result["museHome"].as_str()?);
        home.is_absolute().then(|| home.join("sessions"))
    })();
    drop(tree);
    if let Some(reader) = reader {
        let _ = reader.join();
    }
    result
}

pub(super) fn canonical_root(root: PathBuf) -> PathBuf {
    let Ok(resolved) = fs::canonicalize(&root) else {
        return root;
    };
    #[cfg(windows)]
    if let Some(path) = resolved.to_str() {
        if let Some(network) = path.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{network}"));
        }
        if let Some(drive) = path
            .strip_prefix(r"\\?\")
            .filter(|path| path.as_bytes().get(1) == Some(&b':'))
        {
            return PathBuf::from(drive);
        }
    }
    resolved
}

fn native_binary(display: &Path, environment: &Environment) -> Option<PathBuf> {
    // shortcut: resolve native executables only, add wrapper support with the provider runner.
    if display.components().count() != 1 || display.is_absolute() {
        return crate::provider_run::binary(display).ok();
    }
    let mut name = display.to_owned();
    if cfg!(windows) && name.extension().is_none() {
        name.set_extension("exe");
    }
    let path = environment.iter().find_map(|(key, value)| {
        (key == "PATH" || (cfg!(windows) && key.eq_ignore_ascii_case("PATH"))).then_some(value)
    })?;
    env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| crate::provider_run::binary(&dir.join(&name)).ok())
}

pub(super) fn resolve(instance: &Value, await_refresh: bool) -> Home {
    let configured = instance["config"]["binaryPath"]
        .as_str()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or("muse");
    let display = match configured
        .strip_prefix("~/")
        .or_else(|| configured.strip_prefix("~\\"))
    {
        Some(relative) => host_path().join(relative),
        None => PathBuf::from(configured),
    };
    let mut environment: std::collections::BTreeMap<_, _> = env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    for item in instance["environment"].as_array().into_iter().flatten() {
        if let (Some(key), Some(value)) = (item["name"].as_str(), item["value"].as_str()) {
            if cfg!(windows) {
                environment.retain(|existing, _| !existing.eq_ignore_ascii_case(key));
            }
            environment.insert(key.to_owned(), value.to_owned());
        }
    }
    environment.retain(|key, _| !key.eq_ignore_ascii_case("META_API_KEY"));
    for key in ["MISE_OFFLINE", "MUSE_NO_AUTO_UPDATE"] {
        if cfg!(windows) {
            environment.retain(|existing, _| !existing.eq_ignore_ascii_case(key));
        }
        environment.insert(key.to_owned(), "1".into());
    }
    let environment: Environment = environment.into_iter().collect();
    let entry = {
        let mut homes = HOMES.lock().unwrap_or_else(|error| error.into_inner());
        homes.retain(|(_, _, probe)| {
            probe.get().is_none_or(|(at, result)| {
                result.is_some() || at.elapsed() < Duration::from_secs(30)
            })
        });
        if let Some(index) = homes
            .iter()
            .position(|(path, vars, _)| *path == display && *vars == environment)
        {
            let item = homes.remove(index).unwrap();
            let entry = item.2.clone();
            homes.push_back(item);
            entry
        } else {
            let Some(binary) = native_binary(&display, &environment) else {
                return Home::Unavailable;
            };
            if homes.len() >= 32 {
                let Some(index) = homes.iter().position(|(_, _, probe)| probe.get().is_some())
                else {
                    return Home::Unavailable;
                };
                homes.remove(index);
            }
            let entry = Arc::new(OnceLock::new());
            let result = entry.clone();
            let vars = environment.clone();
            if thread::Builder::new()
                .spawn(move || {
                    let _ = result.set((Instant::now(), probe(&binary, vars)));
                })
                .is_err()
            {
                return Home::Unavailable;
            }
            homes.push_back((display.clone(), environment, entry.clone()));
            entry
        }
    };
    let result = if await_refresh {
        Some(entry.wait())
    } else {
        entry.get()
    };
    match result {
        Some((_, Some(path))) => Home::Found(path.clone()),
        Some((_, None)) => Home::Unavailable,
        None => Home::Pending(display),
    }
}
