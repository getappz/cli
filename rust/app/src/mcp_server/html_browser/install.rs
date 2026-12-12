//! The managed `chrome-headless-shell` of `apps/server/src/preview/PreviewBrowser.ts`: the same
//! pinned release in the same directory, so either server uses what the other installed.

use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

/// `html_render_assets.mjs` holds these to Node's.
const VERSION: &str = "158.0.8127.88";
/// Platform, size and SHA-256 of each zip.
const ARCHIVES: &[(&str, u64, &str)] = &[
    (
        "linux64",
        132_091_593,
        "63401333cc587645bfaeea7f0c90958b327d249251e23954a47f30112ca23d5b",
    ),
    (
        "linux-arm64",
        129_942_265,
        "9f89b7ef6574e4bbf6ddda9f17f1fab5626e93d6f7d852653232d0d3554df975",
    ),
    (
        "mac-arm64",
        105_060_087,
        "69320f6869c4defbbdac8b8fa83aef65dc63975e83bbd06899b75dbea5c464b3",
    ),
    (
        "mac-x64",
        112_314_759,
        "dc1ac31965cb2ec7794aed8c66127aceea304ae15353cd56fc4b8bde44091548",
    ),
    (
        "win32",
        122_509_314,
        "936ad5e7f530bdd66b7261d0a2ceed76b057d429cf31b770a95fd903a7969856",
    ),
    (
        "win64",
        127_879_225,
        "e935ea2d4633495b5e9ab7bc66bcd982806329c0ee9ecbafc1ac9596a3b34cdb",
    ),
];
/// How long a caller waits on an install in progress. Provider tool calls time out near 60s.
const WAIT: Duration = Duration::from_secs(45);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

static INSTALL: Mutex<State> = Mutex::new(State::Idle);
static FINISHED: Condvar = Condvar::new();

enum State {
    Idle,
    Installing,
    Failed(String),
}

fn platform() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "linux64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "aarch64") => "mac-arm64",
        ("macos", "x86_64") => "mac-x64",
        ("windows", "x86") => "win32",
        // There is no Windows arm64 build; Windows on Arm runs the x64 one under emulation.
        ("windows", "x86_64" | "aarch64") => "win64",
        _ => return None,
    })
}

fn executable_name() -> &'static str {
    if cfg!(windows) {
        "chrome-headless-shell.exe"
    } else {
        "chrome-headless-shell"
    }
}

/// `base` is T3's home, beside which `tools` holds managed downloads.
fn root(base: &Path, platform: &str) -> PathBuf {
    base.join("tools/chrome-headless-shell").join(platform)
}

pub(in crate::mcp_server) fn installed(base: &Path) -> Option<PathBuf> {
    let file = root(base, platform()?)
        .join(VERSION)
        .join(executable_name());
    file.is_file().then_some(file)
}

/// The installed browser, starting the install on first use. An install outlives its caller.
pub(in crate::mcp_server) fn executable(base: &Path) -> Result<PathBuf, String> {
    if let Some(file) = installed(base) {
        return Ok(file);
    }
    let (platform, bytes, sha256) = platform()
        .and_then(|platform| ARCHIVES.iter().find(|archive| archive.0 == platform))
        .copied()
        .ok_or_else(|| {
            format!(
                "T3's headless browser is not available on {}-{}: Chrome for Testing has no headless shell for it.",
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        })?;
    let mut state = INSTALL.lock().unwrap();
    if !matches!(*state, State::Installing) {
        *state = State::Installing;
        let root = root(base, platform);
        std::thread::spawn(move || {
            let outcome = install(&root, platform, bytes, sha256);
            *INSTALL.lock().unwrap() = match outcome {
                Ok(()) => State::Idle,
                Err(detail) => State::Failed(detail),
            };
            FINISHED.notify_all();
        });
    }
    let deadline = Instant::now() + WAIT;
    while matches!(*state, State::Installing) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("T3 is installing its headless browser. Try again in a minute.".to_owned());
        }
        state = FINISHED.wait_timeout(state, left).unwrap().0;
    }
    if let State::Failed(detail) = &*state {
        return Err(format!(
            "T3 could not install its headless browser: {detail} Try again."
        ));
    }
    drop(state);
    installed(base)
        .ok_or_else(|| "T3 could not install its headless browser. Try again.".to_owned())
}

fn install(root: &Path, platform: &str, bytes: u64, sha256: &str) -> Result<(), String> {
    let disk = |_: io::Error| {
        "Could not unpack the browser. Check free disk space in T3's home directory.".to_owned()
    };
    fs::create_dir_all(root).map_err(disk)?;
    let staging = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(root)
        .map_err(disk)?;
    let archive = staging.path().join("download.zip");
    let url = format!(
        "https://storage.googleapis.com/chrome-for-testing-public/{VERSION}/{platform}/chrome-headless-shell-{platform}.zip"
    );
    download(&url, &archive, bytes, sha256)?;
    let unpacked = staging.path().join("browser");
    extract(&archive, &unpacked, platform)?;
    let destination = root.join(VERSION);
    let _ = fs::remove_dir_all(&destination);
    fs::rename(&unpacked, &destination).map_err(disk)
}

fn download(url: &str, to: &Path, bytes: u64, sha256: &str) -> Result<(), String> {
    let network = || {
        "The download from storage.googleapis.com failed. Check this machine's network access."
            .to_owned()
    };
    let response = ureq::get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .call()
        .map_err(|_| network())?;
    // One byte more than pinned shows a download that is too large.
    let mut body = response.into_reader().take(bytes + 1);
    let mut file = fs::File::create_new(to).map_err(|_| network())?;
    let mut hash = Sha256::new();
    let mut read = 0;
    let mut chunk = vec![0; 64 * 1024];
    loop {
        let count = body.read(&mut chunk).map_err(|_| network())?;
        if count == 0 {
            break;
        }
        read += count as u64;
        hash.update(&chunk[..count]);
        file.write_all(&chunk[..count]).map_err(|_| network())?;
    }
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if read != bytes || digest != sha256 {
        return Err("The download failed its size or SHA-256 check. Nothing was installed.".into());
    }
    Ok(())
}

fn extract(archive: &Path, to: &Path, platform: &str) -> Result<(), String> {
    let bad = || "Could not unpack the browser.".to_owned();
    let unsafe_entry = || "The archive contains an unexpected or unsafe entry.".to_owned();
    let mut zip =
        zip::ZipArchive::new(fs::File::open(archive).map_err(|_| bad())?).map_err(|_| bad())?;
    let root = format!("chrome-headless-shell-{platform}");
    fs::create_dir(to).map_err(|_| bad())?;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(|_| bad())?;
        // `enclosed_name` refuses `..` and absolute paths.
        let relative = entry
            .enclosed_name()
            .and_then(|name| name.strip_prefix(&root).map(Path::to_owned).ok())
            .ok_or_else(unsafe_entry)?;
        let kind = entry.unix_mode().unwrap_or(0) & 0o170000;
        if ![0, 0o040000, 0o100000].contains(&kind) {
            return Err(unsafe_entry());
        }
        let target = to.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&target).map_err(|_| bad())?;
            continue;
        }
        fs::create_dir_all(target.parent().ok_or_else(unsafe_entry)?).map_err(|_| bad())?;
        let mut file = fs::File::create_new(&target).map_err(|_| bad())?;
        io::copy(&mut entry, &mut file).map_err(|_| bad())?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode().filter(|mode| mode & 0o777 != 0) {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode & 0o777))
                .map_err(|_| bad())?;
        }
    }
    if !to.join(executable_name()).is_file() {
        return Err("The archive does not contain chrome-headless-shell.".into());
    }
    Ok(())
}
