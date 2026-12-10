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

fn download(mut response: impl Read, mut file: fs::File, checksum: &str) -> Result<()> {
    let mut digest = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    let mut total = 0;
    loop {
        let size = response.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        total += size;
        if total > 128 * 1024 * 1024 {
            return Err("The relay client download exceeded 128 MiB.".into());
        }
        digest.update(&buffer[..size]);
        file.write_all(&buffer[..size])?;
    }
    if format!("{:x}", digest.finalize()) != checksum {
        return Err("Downloaded relay client checksum did not match the pinned release.".into());
    }
    file.sync_all()?;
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
    let (platform, arch) = relay_platform();
    let (asset, checksum) = asset(platform, arch)
        .ok_or_else(|| format!("Managed cloudflared is unsupported on {platform}-{arch}."))?;
    let managed = dir
        .parent()
        .unwrap_or(dir)
        .join("tools/cloudflared")
        .join(PINNED)
        .join(format!("{platform}-{arch}"));
    fs::create_dir_all(&managed)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(managed.join(".native-install.lock"))?;
    lock.lock()?;
    let destination = managed.join(relay_executable_name());
    let validate = |path| {
        probe_relay_executable(path, "managed", Duration::from_secs(45))
            .filter(|client| client["version"] == PINNED)
    };
    if let Some(client) = validate(destination.clone()) {
        return Ok(client);
    }

    let staged = tempfile::Builder::new()
        .prefix(".install-")
        .tempdir_in(&managed)?;
    let executable = staged.path().join(relay_executable_name());
    let archive = asset.ends_with(".tgz");
    let download_path = if archive {
        staged.path().join("cloudflared.tgz")
    } else {
        executable.clone()
    };
    println!("Relay client: Downloading...");
    let url = format!(
        "https://github.com/cloudflare/cloudflared/releases/download/{PINNED}/cloudflared-{asset}"
    );
    let response = ureq::AgentBuilder::new()
        .redirects(5)
        .timeout(Duration::from_secs(120))
        .build()
        .get(&url)
        .call()
        .map_err(|_| "Could not download the relay client.")?;
    download(
        response.into_reader(),
        fs::File::create_new(&download_path)?,
        checksum,
    )?;
    println!("Relay client: Installing...");
    if archive {
        let path = download_path
            .to_str()
            .ok_or("The archive path is not valid UTF-8.")?;
        let status = std::process::Command::new("/usr/bin/tar")
            .current_dir(staged.path())
            .args(["-xzf", path, "cloudflared"])
            .stdin(Stdio::null())
            .status()?;
        if !status.success() {
            return Err("Could not extract the relay client.".into());
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
    }
    let mut client = validate(executable.clone())
        .ok_or("The downloaded relay client did not report the pinned version.")?;
    fs::rename(executable, &destination)?;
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
        download(&b"fixture"[..], fs::File::create(&path).unwrap(), &checksum).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"fixture");
        assert!(download(&b"changed"[..], fs::File::create(&path).unwrap(), &checksum).is_err());
    }
}
