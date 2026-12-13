use super::*;
use sha2::{Digest, Sha256};
use std::io::{IsTerminal, Read, Write};

fn asset(platform: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    Some(match (platform, arch) {
        ("darwin", "arm64") => (
            "darwin-arm64.tgz",
            "68b6bc4080ac1330234db2a9002d07f98b000537a1bd531a687b660d4160fa7f",
        ),
        ("darwin", "x64") => (
            "darwin-amd64.tgz",
            "f11fbef4207d715892331917dafd437f032cf4b7137ed64dea3008338c1c613d",
        ),
        ("linux", "arm64") => (
            "linux-arm64",
            "2b7203b4fb0ba28a0c1e12f8855ce2c25f76d266a8d5edafac5540b6812acff6",
        ),
        ("linux", "x64") => (
            "linux-amd64",
            "ae5e8add7884b0531d66bbca4570d1de491ff6da51e4ebe7eb160cdf241d9e42",
        ),
        ("win32", "x64" | "arm64") => (
            "windows-amd64.exe",
            "411b16d40c8d872243efeb52c550053d00af0a8a97fbb32e730fb8aba429eaa8",
        ),
        _ => return None,
    })
}

const RELEASES: &str = "https://github.com/cloudflare/cloudflared/releases/download";

/// Node's `RelayClientInstallError`: a contract `reason` and the message shown for it.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) reason: &'static str,
    pub(crate) message: String,
}

fn fail(reason: &'static str, message: impl Into<String>) -> Failure {
    Failure {
        reason,
        message: message.into(),
    }
}

fn download(
    mut response: impl Read,
    mut file: fs::File,
    checksum: &str,
    report: &mut dyn FnMut(&'static str),
) -> std::result::Result<(), Failure> {
    let written = |_| fail("write_failed", "Could not write the relay client download.");
    let mut digest = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    let mut total = 0;
    loop {
        let size = response.read(&mut buffer).map_err(|_| {
            fail(
                "download_failed",
                "Could not read the downloaded relay client binary.",
            )
        })?;
        if size == 0 {
            break;
        }
        total += size;
        if total > 128 * 1024 * 1024 {
            return Err(fail(
                "download_failed",
                "The relay client download exceeded 128 MiB.",
            ));
        }
        digest.update(&buffer[..size]);
        file.write_all(&buffer[..size]).map_err(written)?;
    }
    report("verifying");
    if format!("{:x}", digest.finalize()) != checksum {
        return Err(fail(
            "invalid_checksum",
            "Downloaded relay client checksum did not match the pinned release.",
        ));
    }
    file.sync_all().map_err(written)?;
    Ok(())
}

pub(super) fn acquire(dir: &Path, ask: bool) -> Result<Option<Value>> {
    let client = relay_client(dir);
    if client["status"] == "available" {
        return Ok(Some(client));
    }
    if configured_value("T3CODE_CLOUDFLARED_PATH", None).is_some() {
        return Err(
            "T3CODE_CLOUDFLARED_PATH must point to a compatible cloudflared executable.".into(),
        );
    }
    if ask {
        if !io::stdin().is_terminal() {
            return Err("Use `t3 up --connect` to install the required relay client without an interactive prompt.".into());
        }
        print!(
            "The T3 relay client is required for T3 Connect. Download and install version {PINNED}? [y/N] "
        );
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Ok(None);
        }
    }

    pinned(dir).map(Some)
}

pub(super) fn pinned(dir: &Path) -> Result<Value> {
    install_pinned(dir, RELEASES, &mut |stage| match stage {
        "downloading" => println!("Relay client: Downloading..."),
        "installing" => println!("Relay client: Installing..."),
        _ => {}
    })
    .map_err(|failure| failure.message.into())
}

/// `cloud.installRelayClient`, as Node's `installWithProgress`: the override when one is set,
/// else the pinned managed client, downloaded when it is not installed yet.
pub(crate) fn install_with_progress(
    dir: &Path,
    report: &mut dyn FnMut(&'static str),
) -> std::result::Result<Value, Failure> {
    // Node swaps the installer for this refusal, so no progress is reported first.
    match connect_refusal() {
        Ok(None) => {}
        Ok(Some(message)) | Err(message) => return Err(fail("managed_by_policy", message)),
    }
    install_from(
        dir,
        configured_value("T3CODE_CLOUDFLARED_PATH", None),
        RELEASES,
        report,
    )
}

fn install_from(
    dir: &Path,
    override_path: Option<String>,
    releases: &str,
    report: &mut dyn FnMut(&'static str),
) -> std::result::Result<Value, Failure> {
    report("checking");
    if let Some(path) = override_path {
        return probe_relay_executable(PathBuf::from(path), "override", Duration::from_secs(10))
            .ok_or_else(|| {
                fail(
                    "override_missing",
                    "T3CODE_CLOUDFLARED_PATH must point to cloudflared 2026.10.3 or newer.",
                )
            });
    }
    install_pinned(dir, releases, report)
}

/// Node's `acquireInstallLock`: `attempts` tries 100 ms apart, then `install_locked`.
fn lock_install(path: &Path, attempts: u32) -> std::result::Result<fs::File, Failure> {
    let unavailable = |_| {
        fail(
            "write_failed",
            "Could not acquire the relay client installation lock.",
        )
    };
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(unavailable)?;
    for attempt in 0..attempts {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(fs::TryLockError::WouldBlock) if attempt + 1 < attempts => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(fs::TryLockError::WouldBlock) => break,
            Err(fs::TryLockError::Error(error)) => return Err(unavailable(error)),
        }
    }
    Err(fail(
        "install_locked",
        "Another relay client installation is still in progress.",
    ))
}

fn install_pinned(
    dir: &Path,
    releases: &str,
    report: &mut dyn FnMut(&'static str),
) -> std::result::Result<Value, Failure> {
    let (platform, arch) = relay_platform();
    let managed = dir
        .parent()
        .unwrap_or(dir)
        .join("tools/cloudflared")
        .join(PINNED)
        .join(format!("{platform}-{arch}"));
    let destination = managed.join(relay_executable_name());
    let installed = || {
        probe_relay_executable(destination.clone(), "managed", Duration::from_secs(45))
            .filter(|client| client["version"] == PINNED)
    };
    if let Some(client) = installed() {
        return Ok(client);
    }
    let (asset, checksum) = asset(platform, arch).ok_or_else(|| {
        fail(
            "unsupported_platform",
            format!(
                "T3 Code does not provide a managed relay client binary for {platform}-{arch}."
            ),
        )
    })?;
    fs::create_dir_all(&managed).map_err(|_| {
        fail(
            "write_failed",
            "Could not create the relay client tool directory.",
        )
    })?;
    report("waiting_for_lock");
    let _lock = lock_install(&managed.join(".native-install.lock"), 100)?;
    if let Some(client) = installed() {
        return Ok(client);
    }

    let install_failed = |_| fail("write_failed", "Could not install the relay client.");
    let staged = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(&managed)
        .map_err(install_failed)?;
    let executable = staged.path().join(relay_executable_name());
    let archive = asset.ends_with(".tgz");
    let download_path = if archive {
        staged.path().join("cloudflared.tgz")
    } else {
        executable.clone()
    };
    report("downloading");
    let response = ureq::AgentBuilder::new()
        .redirects(5)
        .timeout(Duration::from_secs(120))
        .build()
        .get(&format!("{releases}/{PINNED}/cloudflared-{asset}"))
        .call()
        .map_err(|_| fail("download_failed", "Could not download the relay client."))?;
    let file = fs::File::create_new(&download_path).map_err(install_failed)?;
    download(response.into_reader(), file, checksum, report)?;
    report("installing");
    if archive {
        let extracted = std::process::Command::new("/usr/bin/tar")
            .current_dir(staged.path())
            .arg("-xzf")
            .arg(&download_path)
            .arg("cloudflared")
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !extracted {
            return Err(fail("write_failed", "Could not extract the relay client."));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).map_err(|_| {
            fail(
                "write_failed",
                "Could not make the relay client executable.",
            )
        })?;
    }
    report("validating");
    let mut client =
        match probe_relay_executable(executable.clone(), "managed", Duration::from_secs(45)) {
            Some(client) if client["version"] == PINNED => client,
            Some(client) => {
                return Err(fail(
                    "validation_failed",
                    format!(
                        "The downloaded relay client reports version {}, not {PINNED}.",
                        client["version"].as_str().unwrap_or_default()
                    ),
                ));
            }
            None => {
                return Err(fail(
                    "validation_failed",
                    "The downloaded relay client binary did not run.",
                ));
            }
        };
    report("activating");
    fs::rename(executable, &destination)
        .map_err(|_| fail("write_failed", "Could not activate the relay client."))?;
    client["executablePath"] = json!(destination);
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_download_requires_pinned_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("download");
        let checksum = format!("{:x}", Sha256::digest(b"fixture"));
        let file = || fs::File::create(&path).unwrap();
        download(&b"fixture"[..], file(), &checksum, &mut |_| {}).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"fixture");
        let changed = download(&b"changed"[..], file(), &checksum, &mut |_| {});
        assert_eq!(changed.unwrap_err().reason, "invalid_checksum");
    }

    /// A release host that answers one request with `response`.
    fn releases(response: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(response.as_bytes());
        });
        format!("http://{address}")
    }

    fn install(
        override_path: Option<String>,
        releases: &str,
    ) -> (Vec<&'static str>, std::result::Result<Value, Failure>) {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("userdata");
        let mut stages = Vec::new();
        let result = install_from(&state, override_path, releases, &mut |stage| {
            stages.push(stage)
        });
        (stages, result)
    }

    #[test]
    fn relay_install_is_refused_when_policy_turns_connect_off_like_node() {
        let dir = tempfile::tempdir().unwrap();
        let policy = json!({"organization":"Acme","limits":{"connect":false}});
        let mut stages = Vec::new();
        let refused = crate::policy_cli::with_test_policy(Some(policy), || {
            install_with_progress(dir.path(), &mut |stage| stages.push(stage))
        })
        .unwrap_err();
        assert_eq!(refused.reason, "managed_by_policy");
        assert_eq!(refused.message, "Acme's policy does not allow T3 Connect");
        assert!(stages.is_empty());
    }

    #[test]
    fn relay_install_uses_a_compatible_override_like_node() {
        let dir = tempfile::tempdir().unwrap();
        let (name, script) = if cfg!(windows) {
            (
                "cloudflared.cmd",
                "@echo off\r\necho cloudflared version 2026.10.4\r\n",
            )
        } else {
            (
                "cloudflared",
                "#!/bin/sh\necho cloudflared version 2026.10.4\n",
            )
        };
        let path = dir.path().join(name);
        fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (stages, client) = install(Some(path.to_string_lossy().into()), "http://127.0.0.1:1");
        assert_eq!(stages, ["checking"]);
        let client = client.unwrap();
        assert_eq!(client["status"], "available");
        assert_eq!(client["source"], "override");
        assert_eq!(client["version"], PINNED);
        assert_eq!(client["executablePath"], json!(path));
    }

    #[test]
    fn relay_install_fails_on_an_unusable_override_like_node() {
        let (stages, failure) = install(Some("missing-cloudflared".into()), "http://127.0.0.1:1");
        assert_eq!(stages, ["checking"]);
        assert_eq!(failure.unwrap_err().reason, "override_missing");
    }

    #[test]
    fn relay_install_reports_node_stages_and_rejects_unpinned_bytes() {
        let host =
            releases("HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nfixture");
        let (stages, failure) = install(None, &host);
        assert_eq!(
            stages,
            ["checking", "waiting_for_lock", "downloading", "verifying"]
        );
        let failure = failure.unwrap_err();
        assert_eq!(failure.reason, "invalid_checksum");
        assert_eq!(
            failure.message,
            "Downloaded relay client checksum did not match the pinned release."
        );
    }

    #[test]
    fn relay_install_gives_up_on_a_held_lock_like_node() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".native-install.lock");
        let held = lock_install(&path, 1).unwrap();
        let failure = lock_install(&path, 3).unwrap_err();
        assert_eq!(failure.reason, "install_locked");
        assert_eq!(
            failure.message,
            "Another relay client installation is still in progress."
        );
        drop(held);
        lock_install(&path, 1).unwrap();
    }

    #[test]
    fn relay_install_reports_a_failed_download_like_node() {
        let host =
            releases("HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let (stages, failure) = install(None, &host);
        assert_eq!(stages, ["checking", "waiting_for_lock", "downloading"]);
        let failure = failure.unwrap_err();
        assert_eq!(failure.reason, "download_failed");
        assert_eq!(failure.message, "Could not download the relay client.");
    }
}
