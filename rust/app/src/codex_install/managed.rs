use super::inspect;
use crate::{
    provider_run::{self, Tree},
    provider_status::{semver::semver, supports_managed_codex},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, LazyLock, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};
use url::Url;

const PIN: &str = "0.166.0";
const STABLE_METADATA: &str = "https://registry.npmjs.org/@openai/codex/latest";
const RELEASES: &str = "https://github.com/openai/codex/releases/download";
const MAX_ARCHIVE: u64 = 1024 * 1024 * 1024;
const STORAGE: &str =
    "Could not write the managed Codex installation. Check disk space and directory access.";
const PACKAGE: &str = "The Codex package does not match the expected runtime.";
const MISSING: &str = "Set up managed Codex before starting a session.";
const RUNTIME_IN_USE: &str =
    "Stop Codex sessions and sign-in flows before removing its managed runtime.";

#[derive(Clone)]
struct Release {
    version: String,
    target: &'static str,
    url: String,
    sha256: String,
    bytes: Option<u64>,
}

fn pinned() -> Option<Release> {
    // Keep the bundled release aligned with apps/server/src/provider/CodexInstallation.ts.
    let (target, sha256, bytes) = match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => (
            "aarch64-apple-darwin",
            "55a440cb579f970abe7c79ab181e54b0ea4c419be99f333bbd868eebac9c21f0",
            165951869,
        ),
        ("macos", "x86_64") => (
            "x86_64-apple-darwin",
            "1cb65690230be5982c654ba2655e3a3b594dce9c55b780e78bfdfeff829d7ad9",
            180076524,
        ),
        ("linux", "aarch64") => (
            "aarch64-unknown-linux-musl",
            "7821b77dda2e6283fb1f63f3165177a271da8833e857cf673c6ca1c9db3bfcc6",
            187370368,
        ),
        ("linux", "x86_64") => (
            "x86_64-unknown-linux-musl",
            "1d44b28bc4ac9937d7d3532264baa68a507ce364956a0d4ebb856f331cdee254",
            199694962,
        ),
        ("windows", "aarch64") => (
            "aarch64-pc-windows-msvc",
            "9383152a72f97bb5dd148493c8214e4fed38d805aa2c3297cb3739f7f130becf",
            187024318,
        ),
        ("windows", "x86_64") => (
            "x86_64-pc-windows-msvc",
            "d559bb88e74d471265857b93b7f19bc250dae527673b9191b33534478093f6bc",
            202589789,
        ),
        _ => return None,
    };
    Some(Release {
        version: PIN.into(),
        target,
        url: format!("{RELEASES}/rust-v{PIN}/codex-package-{target}.tar.gz"),
        sha256: sha256.into(),
        bytes: Some(bytes),
    })
}

pub(crate) fn default_binary(instance: &Value) -> bool {
    instance["config"]["binaryPath"]
        .as_str()
        .is_none_or(|path| path.is_empty() || path == "codex")
}

fn root(dir: &Path) -> PathBuf {
    dir.parent().unwrap_or(dir).join("tools/codex")
}

fn lifecycle_lock(dir: &Path, name: &str) -> Result<File, &'static str> {
    let tools = dir.parent().unwrap_or(dir).join("tools");
    fs::create_dir_all(&tools).map_err(|_| STORAGE)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(tools.join(name))
        .map_err(|_| STORAGE)
}

pub(crate) fn lease(dir: &Path) -> Result<File, &'static str> {
    shared_lease(lifecycle_lock(dir, ".codex-runtime.lock")?)
}

fn shared_lease(lock: File) -> Result<File, &'static str> {
    lock.try_lock_shared()
        .map_err(|_| "Managed Codex is being cleaned up. Retry the session.")?;
    Ok(lock)
}

/// A lease for a process that outlives its turn, such as a pooled app server. `None` means
/// the executable is not under a managed runtime root.
pub(crate) fn executable_lease(executable: &Path) -> Result<Option<File>, &'static str> {
    let Some(tools) = executable.ancestors().find_map(|ancestor| {
        let tools = ancestor.parent()?;
        (ancestor.file_name()? == "codex" && tools.file_name()? == "tools").then_some(tools)
    }) else {
        return Ok(None);
    };
    match OpenOptions::new()
        .read(true)
        .write(true)
        .open(tools.join(".codex-runtime.lock"))
    {
        Ok(lock) => shared_lease(lock).map(Some),
        Err(_) => Ok(None),
    }
}

/// On Unix a child that another thread is spawning holds a copy of every open descriptor
/// until it execs, so a lease dropped just now can keep its lock for a moment.
fn exclusive(lock: &File) -> bool {
    for _ in 0..100 {
        if lock.try_lock().is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

fn install_lock(dir: &Path) -> Result<File, &'static str> {
    let lock = lifecycle_lock(dir, ".codex-install.lock")?;
    if !exclusive(&lock) {
        return Err("Another Codex installation is already running.");
    }
    Ok(lock)
}

fn protected_paths(dir: &Path) -> Result<Vec<PathBuf>, &'static str> {
    let settings = crate::provider_jobs::settings(dir).map_err(|_| STORAGE)?;
    let mut paths = Vec::new();
    for (id, instance) in settings["providerInstances"]
        .as_object()
        .into_iter()
        .flatten()
    {
        let Some(binary) = instance["config"]["binaryPath"]
            .as_str()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            continue;
        };
        let path = PathBuf::from(binary);
        paths.push(std::path::absolute(&path).map_err(|_| STORAGE)?);
        let env = if path.components().count() == 1 {
            crate::serve::provider_configuration::path_environment(dir, id, instance)
                .map_err(|_| "Could not check a provider instance's configured executable path.")?
        } else {
            None
        };
        let provider = if instance["driver"] == "pi" {
            provider_run::Provider::Pi
        } else {
            provider_run::Provider::Codex
        };
        if let Ok(candidate) = provider_run::binary_on_instance_path(provider, path, env.as_slice())
            && let Ok(resolved) = provider_run::binary(&candidate)
        {
            paths.push(resolved);
        }
    }
    Ok(paths)
}

fn contains_path(directory: &Path, paths: &[PathBuf]) -> bool {
    paths.iter().any(|path| {
        let candidate = path
            .ancestors()
            .find_map(|ancestor| {
                let real = ancestor.canonicalize().ok()?;
                let relative = path.strip_prefix(ancestor).ok()?;
                Some(real.join(relative))
            })
            .unwrap_or_else(|| path.clone());
        candidate.starts_with(directory)
            || (cfg!(windows)
                && candidate
                    .components()
                    .zip(directory.components())
                    .all(|(a, b)| {
                        a.as_os_str()
                            .to_string_lossy()
                            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
                    })
                && candidate.components().count() >= directory.components().count())
    })
}

fn prune(dir: &Path) {
    let _settings = crate::serve::provider_configuration::lock_settings();
    let Ok(lock) = lifecycle_lock(dir, ".codex-runtime.lock") else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }
    let directory = root(dir);
    if !fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.is_dir()) {
        return;
    }
    let Some(active) = read_record(&directory.join("active.json")) else {
        return;
    };
    let Some(version) = active["version"]
        .as_str()
        .filter(|version| valid_version(version))
    else {
        return;
    };
    let Ok(paths) = protected_paths(dir) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| valid_version(name)) else {
            continue;
        };
        if name == version || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        if path
            .canonicalize()
            .is_ok_and(|real| !contains_path(&real, &paths))
        {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn valid_version(version: &str) -> bool {
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[A-Za-z0-9.-]*[A-Za-z0-9])?$").unwrap()
    });
    version.len() <= 128 && PATTERN.is_match(version) && semver(version).is_some()
}

fn digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn read_record(path: &Path) -> Option<Value> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(8193)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 8192 {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn layout(directory: &Path, version: &str, target: &str) -> Option<PathBuf> {
    let manifest = read_record(&directory.join("codex-package.json"))?;
    let suffix = env::consts::EXE_SUFFIX;
    let entrypoint = format!("bin/codex{suffix}");
    if manifest["layoutVersion"] != 1
        || manifest["version"] != version
        || manifest["target"] != target
        || manifest["entrypoint"] != entrypoint
    {
        return None;
    }
    for name in [
        &entrypoint,
        &format!("bin/codex-code-mode-host{suffix}"),
        &format!("codex-path/rg{suffix}"),
    ] {
        let meta = fs::symlink_metadata(directory.join(name)).ok()?;
        if !meta.is_file() || meta.len() == 0 {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                return None;
            }
        }
    }
    let executable = provider_run::binary(&directory.join(entrypoint)).ok()?;
    executable
        .starts_with(directory.canonicalize().ok()?)
        .then_some(executable)
}

fn completed(directory: &Path, version: &str, target: &str) -> Option<(PathBuf, String)> {
    if !fs::symlink_metadata(directory).ok()?.is_dir() {
        return None;
    }
    let record = read_record(&directory.join(".install-complete.json"))?;
    let sha256 = record["sha256"].as_str().filter(|value| digest(value))?;
    if record["version"] != version || record["target"] != target {
        return None;
    }
    Some((layout(directory, version, target)?, sha256.to_owned()))
}

fn saved(dir: &Path) -> Option<Runtime> {
    let release = pinned()?;
    let root = root(dir);
    let active = read_record(&root.join("active.json"))?;
    let version = active["version"]
        .as_str()
        .filter(|version| valid_version(version))?;
    if !supports_managed_codex(version) {
        return None;
    }
    let (path, _) = completed(&root.join(version), version, release.target)?;
    Some(Runtime {
        path,
        version: version.into(),
        source: "managed",
    })
}

#[derive(Clone)]
struct Runtime {
    path: PathBuf,
    version: String,
    source: &'static str,
}

pub(crate) fn resolve(dir: &Path) -> Result<(PathBuf, String), String> {
    local(dir)
        .or_else(|| saved(dir))
        .map(|runtime| (runtime.path, runtime.version))
        .ok_or_else(|| MISSING.into())
}

fn run_probe(
    executable: &Path,
    args: &[&str],
    deadline: Instant,
    active: &impl Fn() -> bool,
) -> Option<String> {
    if !active() {
        return None;
    }
    let mut command = Command::new(executable);
    command
        .args(args)
        .current_dir(executable.parent()?)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped());
    for key in [
        "CODEX_HOME",
        "ACCESS_TOKEN",
        "OPENAI_API_KEY",
        "OPENAI_BASE_URL",
        "T3CODE_CODEX_LAUNCH_ARGS",
    ] {
        command.env_remove(key);
    }
    let mut child = Tree::new(&mut command).ok()?;
    let mut stdout = child.child_mut().stdout.take()?.take(8193);
    let output = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).ok()?;
        (bytes.len() <= 8192).then_some(bytes)
    });
    loop {
        if !active() || Instant::now() >= deadline {
            return None;
        }
        if let Some(status) = child.try_wait().ok()? {
            drop(child);
            return status
                .success()
                .then(|| String::from_utf8(output.join().ok()??).ok())?;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn local(dir: &Path) -> Option<Runtime> {
    local_on_path(dir, &env::var_os("PATH")?)
}

fn local_on_path(dir: &Path, search: &std::ffi::OsStr) -> Option<Runtime> {
    type Fingerprint = (PathBuf, u64, Option<SystemTime>, Option<String>);
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, (Fingerprint, String)>>> =
        LazyLock::new(Mutex::default);
    let names: &[&str] = if cfg!(windows) {
        &["codex.exe", "codex.cmd", "codex.bat"]
    } else {
        &["codex"]
    };
    let candidate = env::split_paths(search)
        .filter(|path| path.is_absolute())
        .flat_map(|path| names.iter().map(move |name| path.join(name)))
        .find(|path| path.is_file())?;
    let real = candidate.canonicalize().ok()?;
    let managed = root(dir);
    if real.starts_with(managed.canonicalize().unwrap_or(managed)) {
        return None;
    }
    let layout = inspect(&candidate, &real);
    let kind = layout["kind"].as_str()?;
    let metadata = fs::metadata(&real).ok()?;
    let npm = layout["npmVersion"].as_str().map(str::to_owned);
    let cacheable = kind == "native" || npm.is_some();
    let fingerprint = (real, metadata.len(), metadata.modified().ok(), npm);
    let cached = CACHE
        .lock()
        .unwrap()
        .get(&candidate)
        .and_then(|(cached, version)| (cached == &fingerprint).then(|| version.clone()));
    let version = match cached {
        Some(version) => version,
        None => {
            let deadline = Instant::now() + Duration::from_secs(5);
            let output = run_probe(&candidate, &["--version"], deadline, &|| true)?;
            let version = output.trim().strip_prefix("codex-cli ")?;
            if !valid_version(version) || version.contains('-') || !supports_managed_codex(version)
            {
                return None;
            }
            run_probe(&candidate, &["app-server", "--help"], deadline, &|| true)?;
            if cacheable {
                CACHE
                    .lock()
                    .unwrap()
                    .insert(candidate.clone(), (fingerprint, version.into()));
            }
            version.to_owned()
        }
    };
    supports_managed_codex(&version).then_some(Runtime {
        path: candidate,
        version,
        source: "local",
    })
}

fn fetch(url: &str, timeout: Duration) -> Option<ureq::Response> {
    let agent = ureq::AgentBuilder::new()
        .timeout(timeout)
        .timeout_read(Duration::from_secs(10))
        .redirects(0)
        .build();
    let mut url = Url::parse(url).ok()?;
    for _ in 0..6 {
        let response = agent.get(url.as_str()).call().ok()?;
        if response.status() == 200 {
            return Some(response);
        }
        if !matches!(response.status(), 301 | 302 | 303 | 307 | 308) {
            return None;
        }
        url = url.join(response.header("Location")?).ok()?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return None;
        }
    }
    None
}

fn metadata(url: &str) -> Option<String> {
    let mut bytes = Vec::new();
    fetch(url, Duration::from_secs(10))?
        .into_reader()
        .take(65537)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= 65536).then(|| String::from_utf8(bytes).ok())?
}

fn upstream(pinned: &Release, latest_url: &str, releases_url: &str) -> Option<Release> {
    let latest: Value = serde_json::from_str(&metadata(latest_url)?).ok()?;
    let version = latest["version"].as_str()?;
    if !valid_version(version) || version.contains('-') || !supports_managed_codex(version) {
        return None;
    }
    let base = format!("{releases_url}/rust-v{version}");
    let filename = format!("codex-package-{}.tar.gz", pinned.target);
    let list = metadata(&format!("{base}/codex-package_SHA256SUMS"))?;
    let sha256 = list.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        let hash = words.next()?;
        let name = words.next()?.trim_start_matches('*');
        (name == filename && words.next().is_none() && digest(hash))
            .then(|| hash.to_ascii_lowercase())
    })?;
    Some(Release {
        version: version.into(),
        target: pinned.target,
        url: format!("{base}/{filename}"),
        sha256,
        bytes: None,
    })
}

fn download(
    release: &Release,
    archive: &Path,
    progress: impl Fn(u64) -> bool,
) -> Result<(), &'static str> {
    if !progress(0) {
        return Err("Installation cancelled.");
    }
    let response = fetch(&release.url, Duration::from_secs(45 * 60))
        .ok_or("Could not download the Codex package. Try again later.")?;
    let mut reader = response.into_reader();
    let mut archive = File::create(archive).map_err(|_| STORAGE)?;
    let mut hash = Sha256::new();
    let mut downloaded = 0;
    let mut buffer = [0; 64 * 1024];
    while progress(downloaded) {
        let size = reader
            .read(&mut buffer)
            .map_err(|_| "The Codex download was interrupted.")?;
        if size == 0 {
            if release.bytes.is_some_and(|size| size != downloaded)
                || format!("{:x}", hash.finalize()) != release.sha256
            {
                return Err("The Codex download failed its size or SHA-256 check.");
            }
            return Ok(());
        }
        downloaded += size as u64;
        if downloaded > release.bytes.unwrap_or(MAX_ARCHIVE) {
            return Err("The Codex download exceeded the expected release size.");
        }
        hash.update(&buffer[..size]);
        archive.write_all(&buffer[..size]).map_err(|_| STORAGE)?;
    }
    Err("Installation cancelled.")
}

fn install(
    dir: &Path,
    release: &Release,
    update: impl Fn(&str, u64) -> bool,
) -> Result<(PathBuf, File), &'static str> {
    if !valid_version(&release.version)
        || !supports_managed_codex(&release.version)
        || !digest(&release.sha256)
        || pinned().is_none_or(|pin| pin.target != release.target)
    {
        return Err(PACKAGE);
    }
    let directory = root(dir);
    fs::create_dir_all(&directory).map_err(|_| STORAGE)?;
    let lock = install_lock(dir)?;
    let version = &release.version;
    if saved(dir).is_some_and(|current| semver(&current.version) > semver(version)) {
        return Err("A newer managed Codex runtime is already active.");
    }
    let destination = directory.join(version);
    let staging = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(&directory)
        .map_err(|_| STORAGE)?;
    let already_installed = destination.exists();
    let runtime = if already_installed {
        destination.clone()
    } else {
        let archive = staging.path().join("download.tar.gz");
        download(release, &archive, |bytes| update("downloading", bytes))?;
        let runtime = staging.path().join("runtime");
        fs::create_dir(&runtime).map_err(|_| STORAGE)?;
        provider_run::extract_release_archive(
            &archive,
            "download.tar.gz",
            &runtime,
            Path::new("codex"),
            &|| update("extracting", 0),
        )
        .map_err(|_| "Could not extract the Codex package safely.")?;
        runtime
    };
    let executable = if already_installed {
        let (path, sha256) = completed(&runtime, version, release.target).ok_or(PACKAGE)?;
        if sha256 != release.sha256 {
            return Err(PACKAGE);
        }
        path
    } else {
        layout(&runtime, version, release.target).ok_or(PACKAGE)?
    };
    if !update("verifying", 0) {
        return Err("Installation cancelled.");
    }
    verify(&executable, version, &|| update("verifying", 0))?;
    if !already_installed {
        File::create_new(runtime.join(".install-complete.json"))
            .and_then(|mut file| {
                file.write_all(
                    json!({
                        "version":version,"target":release.target,"sha256":release.sha256,
                    })
                    .to_string()
                    .as_bytes(),
                )
            })
            .map_err(|_| STORAGE)?;
        rename_runtime(&runtime, &destination)?;
    }
    let executable = completed(&destination, version, release.target)
        .ok_or(PACKAGE)?
        .0;
    // The manager serializes this commit with cancellation.
    Ok((executable, lock))
}

fn rename_runtime(from: &Path, to: &Path) -> Result<(), &'static str> {
    for attempt in 0..=10 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error)
                if cfg!(windows)
                    && attempt < 10
                    && matches!(error.raw_os_error(), Some(5 | 32 | 33)) =>
            {
                thread::sleep(Duration::from_millis(100))
            }
            Err(_) => return Err(STORAGE),
        }
    }
    Err(STORAGE)
}

fn verify(path: &Path, version: &str, active: &impl Fn() -> bool) -> Result<(), &'static str> {
    let output = run_probe(
        path,
        &["--version"],
        Instant::now() + Duration::from_secs(90),
        active,
    )
    .ok_or("Could not verify the Codex executable.")?;
    if output.trim() != format!("codex-cli {version}") {
        return Err("The Codex executable reported the wrong version.");
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Manager {
    inner: Mutex<Installation>,
}

#[derive(Default)]
struct Installation {
    state: Option<Value>,
    operation_running: bool,
    checking: bool,
    checked_at: Option<Instant>,
    upstream: Option<Release>,
}

fn offer(installed: Option<&Runtime>, upstream: Option<&Release>) -> Option<Release> {
    let pinned = pinned();
    match installed {
        None => pinned,
        Some(runtime) if runtime.source == "local" => None,
        Some(runtime) => [pinned.as_ref(), upstream]
            .into_iter()
            .flatten()
            .filter(|release| semver(&release.version) > semver(&runtime.version))
            .max_by_key(|release| semver(&release.version))
            .cloned(),
    }
}

fn outdated(active: Option<&Runtime>, pin: Option<&Release>) -> bool {
    active
        .zip(pin)
        .is_some_and(|(active, pin)| semver(&active.version) < semver(&pin.version))
}

fn offered(state: &mut Value, installed: Option<&Runtime>, release: Option<&Release>) {
    state["version"] = json!(
        release
            .map(|release| release.version.as_str())
            .or_else(|| installed.map(|runtime| runtime.version.as_str()))
    );
    state["totalBytes"] = json!(release.and_then(|release| release.bytes));
}

fn snapshot(installed: Option<&Runtime>, upstream: Option<&Release>) -> Value {
    let mut state = json!({
        "driver":"codex", "operationId":null,
        "phase":if installed.is_some_and(|runtime| runtime.source == "local") { "succeeded" } else { "idle" },
        "downloadedBytes":0, "installedVersion":installed.map(|runtime| &runtime.version),
        "executablePath":installed.map(|runtime| &runtime.path),
        "source":installed.map(|runtime| runtime.source), "canRemove":false, "message":null,
    });
    offered(&mut state, installed, offer(installed, upstream).as_ref());
    state
}

impl Manager {
    pub(crate) fn state(&self, dir: &Path) -> Value {
        let inner = self.inner.lock().unwrap();
        let mut state = inner
            .state
            .clone()
            .unwrap_or_else(|| snapshot(saved(dir).as_ref(), inner.upstream.as_ref()));
        state["canRemove"] = json!(can_remove(dir));
        state
    }

    pub(crate) fn watch(self: &Arc<Self>, dir: PathBuf, check_updates: bool) {
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.checking
                || inner.operation_running
                || inner
                    .checked_at
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(3600))
            {
                return;
            }
            inner.checking = true;
        }
        let manager = self.clone();
        tokio::task::spawn_blocking(move || {
            if root(&dir).is_dir()
                && let Ok(_lock) = install_lock(&dir)
            {
                prune(&dir);
            }
            let local = local(&dir);
            let update = if local.is_none() && check_updates {
                pinned().and_then(|pin| upstream(&pin, STABLE_METADATA, RELEASES))
            } else {
                None
            };
            let mut inner = manager.inner.lock().unwrap();
            inner.checking = false;
            inner.checked_at = Some(Instant::now());
            if let Some(update) = update {
                inner.upstream = Some(update);
            }
            if inner.operation_running {
                return;
            }
            let runtime = local.or_else(|| saved(&dir));
            match inner.state.as_ref() {
                Some(state) if state["operationId"].is_string() => {
                    let chosen = offer(runtime.as_ref(), inner.upstream.as_ref());
                    offered(
                        inner.state.as_mut().unwrap(),
                        runtime.as_ref(),
                        chosen.as_ref(),
                    );
                }
                _ => inner.state = Some(snapshot(runtime.as_ref(), inner.upstream.as_ref())),
            }
        });
    }

    /// A supported older runtime still resolves, so a raised bundled pin needs its own update.
    pub(crate) fn upgrade_on_startup(self: &Arc<Self>, dir: PathBuf) -> bool {
        if local(&dir).is_some() || !outdated(saved(&dir).as_ref(), pinned().as_ref()) {
            return false;
        }
        self.start(dir, || true).is_ok()
    }

    pub(crate) fn start(
        self: &Arc<Self>,
        dir: PathBuf,
        permitted: impl Fn() -> bool,
    ) -> Result<Value, &'static str> {
        {
            let inner = self.inner.lock().unwrap();
            if inner.operation_running {
                return Ok(inner.state.clone().unwrap());
            }
        }
        let local = local(&dir);
        if !permitted() {
            return Err("Provider installation permission was revoked.");
        }
        let mut inner = self.inner.lock().unwrap();
        if inner.operation_running {
            return Ok(inner.state.clone().unwrap());
        }
        if let Some(local) = local {
            let mut state = snapshot(Some(&local), None);
            state["canRemove"] = json!(can_remove(&dir));
            inner.state = Some(state.clone());
            return Ok(state);
        }
        let previous = saved(&dir);
        let release = offer(previous.as_ref(), inner.upstream.as_ref());
        if release.is_none() && previous.is_none() {
            return Err("OpenAI does not publish a managed Codex runtime for this platform.");
        }
        let mut state = snapshot(previous.as_ref(), inner.upstream.as_ref());
        state["canRemove"] = json!(can_remove(&dir));
        let id = uuid::Uuid::new_v4().to_string();
        state["operationId"] = json!(id);
        state["phase"] = json!(if release.is_some() {
            "downloading"
        } else {
            "verifying"
        });
        state["message"] = json!(if release.is_some() {
            "Downloading Codex."
        } else {
            "Checking Codex."
        });
        inner.state = Some(state.clone());
        inner.operation_running = true;
        let manager = self.clone();
        tokio::task::spawn_blocking(move || manager.work(&dir, release, previous));
        Ok(state)
    }

    fn work(&self, dir: &Path, release: Option<Release>, previous: Option<Runtime>) {
        let update = |phase: &str, bytes: u64| {
            let mut inner = self.inner.lock().unwrap();
            let state = inner.state.as_mut().unwrap();
            if state["phase"] == "cancelled" {
                return false;
            }
            if state["phase"] != phase {
                state["phase"] = json!(phase);
                state["message"] = json!(match phase {
                    "extracting" => "Extracting Codex.",
                    "verifying" => "Checking Codex.",
                    _ => "Downloading Codex.",
                });
            }
            if phase == "downloading" {
                state["downloadedBytes"] = json!(bytes);
            }
            true
        };
        let result = if let Some(release) = release {
            install(dir, &release, update).map(|(path, lock)| {
                (
                    Runtime {
                        path,
                        version: release.version,
                        source: "managed",
                    },
                    Some(lock),
                )
            })
        } else {
            let previous = previous.unwrap();
            verify(&previous.path, &previous.version, &|| {
                update("verifying", 0)
            })
            .map(|()| (previous, None))
        };
        let mut inner = self.inner.lock().unwrap();
        inner.operation_running = false;
        let prior = inner.state.as_ref().unwrap();
        if prior["phase"] == "cancelled" {
            return;
        }
        let operation = prior["operationId"].clone();
        let bytes = prior["downloadedBytes"].clone();
        let result = result.and_then(|(runtime, lock)| {
            if let Some(_lock) = lock {
                activate(dir, &runtime.version)?;
                prune(dir);
            }
            Ok(runtime)
        });
        match result {
            Ok(runtime) => {
                let mut state = snapshot(Some(&runtime), inner.upstream.as_ref());
                state["operationId"] = operation;
                state["downloadedBytes"] = bytes;
                state["phase"] = json!("succeeded");
                inner.state = Some(state);
                crate::provider_status::managed_codex_install_changed(dir);
            }
            Err(error) => {
                let state = inner.state.as_mut().unwrap();
                state["phase"] = json!("failed");
                state["message"] = json!(error);
            }
        }
    }

    pub(crate) fn cancel(&self, id: &str) -> Result<Value, &'static str> {
        let mut inner = self.inner.lock().unwrap();
        let running = inner.operation_running;
        let state = inner
            .state
            .as_mut()
            .filter(|state| state["operationId"] == id)
            .ok_or(
                "This installation is no longer current. Refresh its status before cancelling.",
            )?;
        if running {
            state["phase"] = json!("cancelled");
            state["message"] = json!("Installation cancelled. The previous runtime is unchanged.");
        }
        Ok(state.clone())
    }

    pub(crate) fn remove(
        &self,
        dir: &Path,
        permitted: impl Fn() -> bool,
    ) -> Result<Value, &'static str> {
        let mut inner = self.inner.lock().unwrap();
        if inner.operation_running {
            return Err(RUNTIME_IN_USE);
        }
        let _install = install_lock(dir)?;
        {
            let lock = lifecycle_lock(dir, ".codex-runtime.lock")?;
            if !exclusive(&lock) {
                return Err(RUNTIME_IN_USE);
            }
            let _settings = crate::serve::provider_configuration::lock_settings();
            let directory = root(dir);
            if !permitted() {
                return Err("Provider installation permission was revoked.");
            }
            match fs::symlink_metadata(&directory) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(STORAGE),
                Ok(metadata) => {
                    if !metadata.is_dir() {
                        return Err(STORAGE);
                    }
                    let real = directory.canonicalize().map_err(|_| STORAGE)?;
                    if contains_path(&real, &protected_paths(dir)?) {
                        return Err(
                            "A provider instance uses a custom path inside managed Codex. Clear that path before removing it.",
                        );
                    }
                    fs::remove_dir_all(directory).map_err(|_| {
                    "Could not remove the managed Codex runtime. Check for open processes and try again."
                })?;
                }
            }
        }
        let runtime = local(dir);
        let state = snapshot(runtime.as_ref(), inner.upstream.as_ref());
        inner.state = Some(state.clone());
        crate::provider_status::managed_codex_install_changed(dir);
        Ok(state)
    }
}

// Matches Node: an existing root is removable when it has entries or cannot be read.
fn can_remove(dir: &Path) -> bool {
    let directory = root(dir);
    directory.exists()
        && fs::read_dir(directory).map_or(true, |mut entries| entries.next().is_some())
}

fn activate(dir: &Path, version: &str) -> Result<(), &'static str> {
    if saved(dir).is_some_and(|current| semver(&current.version) > semver(version)) {
        return Err("A newer managed Codex runtime is already active.");
    }
    crate::theme_cli::atomic(
        &root(dir).join("active.json"),
        json!({"version":version}).to_string().as_bytes(),
    )
    .map_err(|_| STORAGE)
}

#[cfg(test)]
#[path = "../../tests/fixtures/compiler.rs"]
mod compiler;
#[cfg(test)]
mod tests;
