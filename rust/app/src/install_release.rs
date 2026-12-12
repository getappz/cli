use super::*;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{cmp::Ordering, io::Read, process::Stdio, time::Duration};
use url::Url;
#[derive(Default)]
pub(super) struct Options {
    pub version: Option<String>,
    pub channel: Option<String>,
    pub token: Option<String>,
    pub downgrade: bool,
}
fn track(v: &str) -> &'static str {
    if v.contains("-nightly.") {
        "nightly"
    } else if v.contains("-preview.") {
        "preview"
    } else {
        "stable"
    }
}
fn version_cmp(a: &str, b: &str) -> Ordering {
    fn key(v: &str) -> (Vec<(usize, &str)>, bool, Option<&str>, Vec<(usize, &str)>) {
        let (core, suffix) = v.split_once('-').unwrap_or((v, ""));
        let mut suffix = suffix.split('.');
        let channel = suffix.next().filter(|s| !s.is_empty());
        let numeric = |s: &str| s.trim_start_matches('0').len();
        (
            core.split('.').map(|s| (numeric(s), s)).collect(),
            channel.is_none(),
            channel,
            suffix.map(|s| (numeric(s), s)).collect(),
        )
    }
    key(a).cmp(&key(b))
}
fn http(url: &Url, token: Option<&str>) -> Result<Box<dyn Read + Send + Sync>> {
    let trusted = url.scheme() == "https"
        || url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    if !trusted {
        return Err("Release URLs must use HTTPS or a loopback mirror.".into());
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(120))
        .build();
    let mut req = agent
        .get(url.as_str())
        .set("User-Agent", "t3-standalone-updater");
    if url.host_str() == Some("api.github.com") && url.path().contains("/releases/assets/") {
        req = req.set("Accept", "application/octet-stream");
    }
    if let Some(token) = token.filter(|_| url.host_str() == Some("api.github.com")) {
        req = req.set("Authorization", &format!("Bearer {token}"));
    }
    req.call().map(|r| r.into_reader()).map_err(|e| match e {
        ureq::Error::Status(status, _) => format!("Release source returned HTTP {status}.").into(),
        _ => "Could not reach the release source.".into(),
    })
}
fn text(url: &Url, token: Option<&str>) -> Result<String> {
    let mut s = String::new();
    http(url, token)?.take(4_000_001).read_to_string(&mut s)?;
    if s.len() > 4_000_000 {
        return Err("Release metadata too large.".into());
    }
    Ok(s)
}
fn url(base: &str, parts: &[&str]) -> Result<Url> {
    let mut u = Url::parse(base)?;
    u.path_segments_mut()
        .map_err(|_| "Invalid release URL")?
        .pop_if_empty()
        .extend(parts);
    Ok(u)
}
fn newest(channel: &str, mirror: Option<&str>, token: Option<&str>) -> Result<String> {
    if let Some(mirror) = mirror {
        if channel == "preview" {
            return Err("Select an exact preview version for this mirror.".into());
        }
        let suffix = match (env::consts::OS, env::consts::ARCH) {
            ("macos", _) => "-mac",
            ("linux", "aarch64") => "-linux-arm64",
            ("linux", _) => "-linux",
            _ => "",
        };
        let file = format!(
            "{}{suffix}.yml",
            if channel == "stable" {
                "latest"
            } else {
                "nightly"
            }
        );
        let s = text(&url(mirror, &[&file])?, None)?;
        let v = regex::Regex::new(r#"(?m)^version:\s*["']?([^"'\s]+)"#)?
            .captures(&s)
            .and_then(|c| c.get(1))
            .ok_or("Missing mirror version")?
            .as_str();
        if track(checked_version(v)?) != channel {
            return Err("Mirror returned a different release channel.".into());
        }
        return Ok(v.into());
    }
    for page in 1..=10 {
        let u = Url::parse(&format!(
            "https://api.github.com/repos/getappz/cli/releases?per_page=100&page={page}"
        ))?;
        let records: Vec<Value> = serde_json::from_str(&text(&u, token)?)?;
        for r in &records {
            if r["draft"] == true && token.is_none() {
                continue;
            }
            if let Some(v) = r["tag_name"].as_str().and_then(|s| s.strip_prefix(TAG))
                && checked_version(v).is_ok()
                && track(v) == channel
            {
                return Ok(v.into());
            }
        }
        if records.len() < 100 {
            break;
        }
    }
    Err(format!("No {channel} release was found.").into())
}
const MAX: u64 = 512 * 1024 * 1024;
// The repository also releases the appz CLI under plain `v` tags.
const TAG: &str = "appz-code-v";
pub(super) fn download(
    layout: &Layout,
    v: &str,
    base: &str,
    token: Option<&str>,
    require_published: bool,
    database: &Path,
) -> Result<PathBuf> {
    let target = layout.image(v)?;
    let cached = real_image(&target, v)?;
    if cached && !require_published {
        preflight(&target, database, v)?;
        return Ok(target);
    }
    if target.exists() && !cached {
        return Err("The pinned executable is unrecognized.".into());
    }
    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return Err("Unsupported release architecture".into()),
    };
    let os = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let stem = format!("appz-code-{v}-{os}-{arch}");
    let file = format!("{stem}.{}", if cfg!(windows) { "zip" } else { "tar.gz" });
    let tag = format!("{TAG}{v}");
    let mut assets = std::collections::HashMap::new();
    if token.is_some() {
        let api = Url::parse(&format!(
            "https://api.github.com/repos/getappz/cli/releases/tags/{tag}"
        ))?;
        let release: Value = serde_json::from_str(&text(&api, token)?)?;
        for a in release["assets"]
            .as_array()
            .ok_or("Cannot read GitHub release assets.")?
        {
            if let (Some(name), Some(id)) = (a["name"].as_str(), a["id"].as_u64()) {
                assets.insert(
                    name.to_owned(),
                    Url::parse(&format!(
                        "https://api.github.com/repos/getappz/cli/releases/assets/{id}"
                    ))?,
                );
            }
        }
    }
    let asset = |name: &str| -> Result<Url> {
        if token.is_some() {
            return assets
                .get(name)
                .cloned()
                .ok_or_else(|| format!("Release asset {name} is unavailable.").into());
        }
        url(base, &[&tag, name])
    };
    let sums = text(&asset("SHA256SUMS")?, token)?;
    let hash = sums
        .lines()
        .find_map(|s| {
            let mut parts = s.split_whitespace();
            let digest = parts.next()?;
            if parts.next()?.trim_start_matches('*') == file
                && digest.len() == 64
                && digest.bytes().all(|b| b.is_ascii_hexdigit())
            {
                Some(digest.to_ascii_lowercase())
            } else {
                None
            }
        })
        .ok_or("The release does not provide a checksum for this machine.")?;
    let archive = NamedTempFile::new_in(&layout.runtime)?;
    let mut reader = http(&asset(&file)?, token)?.take(MAX + 1);
    if io::copy(&mut reader, &mut archive.as_file())? > MAX {
        return Err("Release archive is too large.".into());
    }
    let mut digest = Sha256::new();
    io::copy(&mut fs::File::open(archive.path())?, &mut digest)?;
    if format!("{:x}", digest.finalize()) != hash {
        return Err("The release archive checksum did not match SHA256SUMS.".into());
    }
    let dir = target.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut staged = tempfile::Builder::new()
        .suffix(env::consts::EXE_SUFFIX)
        .tempfile_in(dir)?;
    // The executable is streamed, so no archive entry chooses where it lands.
    let tar = if cfg!(windows) {
        env::var_os("SystemRoot")
            .map(PathBuf::from)
            .ok_or("Missing SystemRoot")?
            .join("System32/tar.exe")
    } else {
        PathBuf::from("/usr/bin/tar")
    };
    let extract = || {
        let mut command = Command::new(&tar);
        #[cfg(target_os = "linux")]
        command.arg("--use-compress-program=/usr/bin/gzip");
        command
    };
    let mut child = extract()
        .arg("-xOf")
        .arg(archive.path())
        .arg(format!("{stem}/{BIN}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let copy = io::copy(&mut child.stdout.take().unwrap().take(MAX + 1), &mut staged);
    if !copy.as_ref().is_ok_and(|n| *n <= MAX) {
        let _ = child.kill();
    }
    let ok = child.wait()?.success();
    if copy? > MAX || !ok {
        return Err("Unable to read the release executable.".into());
    }
    if !real_image(staged.path(), v)? {
        return Err(
            "The release does not contain the requested standalone Rust executable.".into(),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(staged.path(), fs::Permissions::from_mode(0o755))?
    }
    if cached {
        let digest_file = |p: &Path| -> Result<_> {
            let mut hash = Sha256::new();
            io::copy(&mut fs::File::open(p)?, &mut hash)?;
            Ok(hash.finalize())
        };
        if digest_file(&target)? != digest_file(staged.path())? {
            return Err("Cached executable differs from the managed release.".into());
        }
        preflight(&target, database, v)?;
    } else {
        // The Windows loader needs the staging file's writable handle closed.
        let staged = staged.into_temp_path();
        preflight(&staged, database, v)?;
        // The web app sits beside the executable. tar keeps entries inside the staging
        // folder, and the archive has passed its checksum.
        let client = dir.join(CLIENT);
        if metadata(&client)?.is_none() {
            let unpacked = tempfile::tempdir_in(dir)?;
            let status = extract()
                .arg("-xf")
                .arg(archive.path())
                .arg("-C")
                .arg(unpacked.path())
                .arg(format!("{stem}/{CLIENT}"))
                .status()?;
            if !status.success() {
                return Err("The release does not contain the web app.".into());
            }
            fs::rename(unpacked.path().join(&stem).join(CLIENT), &client)?;
        }
        persist_durably(staged, &target)?;
    }
    Ok(target)
}

fn preflight(target: &Path, database: &Path, version: &str) -> Result<()> {
    let output = Command::new(target)
        .arg("__service-preflight")
        .arg("--database-path")
        .arg(database)
        .args(["--launcher-protocol", "4"])
        .output()?;
    let outcome: Value = serde_json::from_slice(&output.stdout)?;
    if !output.status.success() || outcome["status"] != "ready" || outcome["version"] != version {
        return Err(outcome["reason"]
            .as_str()
            .unwrap_or("Release preflight failed.")
            .into());
    }
    Ok(())
}

fn check_update_policy(policy: Option<&Value>, channel: &str) -> Result<()> {
    if let Some(doc) = policy {
        let organization = doc["organization"].as_str().unwrap_or("Your organization");
        if doc.pointer("/limits/updates/mode").is_some_and(|mode| mode == "off") {
            return Err(format!("{organization} manages Appz Studio updates.").into());
        }
        if channel != "stable"
            && doc
                .pointer("/limits/updates/allowNightly")
                .is_some_and(|allow| allow == false)
        {
            return Err(format!("{organization} manages Appz Studio updates. Only stable releases can be installed.").into());
        }
    }
    Ok(())
}
const RELEASE_BASE: &str = "https://github.com/getappz/cli/releases/download";

pub(super) fn stage_source(
    database: &Path,
    version: &str,
    target_migration: Option<i64>,
) -> Result<(String, bool)> {
    let channel = track(checked_version(version)?);
    let installed = crate::policy_cli::installed_policy()?;
    let policy = installed.as_ref().map(|(_, document)| document);
    check_update_policy(policy, channel)?;
    let current_channel = track(VERSION);
    if current_channel != channel && current_channel != "preview" && channel != "preview" {
        let current = match crate::migrations::history(database) {
            crate::migrations::History::Recorded(history) => history.iter().map(|m| m.id).max(),
            _ => None,
        };
        let (Some(current), Some(target)) = (current, target_migration) else {
            return Err(format!("Cannot confirm this database works with appz-code {version}. Switch tracks from Settings → About → Update track, which checks it first.").into());
        };
        if target < current {
            return Err(format!("This database has changes appz-code {version} does not support yet; it stays on this release.").into());
        }
    }
    let mirror = policy.and_then(|doc| doc.pointer("/limits/updates/feedUrl")?.as_str());
    let source = env::var("T3CODE_RELEASE_BASE_URL").ok();
    let source = mirror.or(source.as_deref().filter(|url| !url.trim().is_empty()));
    Ok((source.unwrap_or(RELEASE_BASE).to_owned(), mirror.is_some()))
}

/// A crash before the page cache is written back must not leave a truncated executable
/// under the name the launcher is about to use.
pub(super) fn persist_durably(staged: tempfile::TempPath, target: &Path) -> Result<()> {
    // `fs::copy` replaces the file, so flush through the path rather than the first handle.
    fs::OpenOptions::new()
        .read(true)
        .write(cfg!(windows))
        .open(&staged)?
        .sync_all()?;
    staged.persist_noclobber(target)?;
    // NTFS journals the rename, and Windows cannot open a directory this way.
    #[cfg(unix)]
    for dir in target.ancestors().skip(1).take(3) {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}
pub(super) fn update(layout: &Layout, opts: Options, yes: bool) -> Result<()> {
    let policy = crate::policy_cli::installed_policy()?;
    let mirror = policy
        .as_ref()
        .and_then(|(_, p)| p.pointer("/limits/updates/feedUrl")?.as_str());
    let release_env = env::var("T3CODE_RELEASE_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let source = mirror.or(release_env.as_deref());
    let token = opts
        .token
        .or_else(|| env::var("GH_TOKEN").ok())
        .or_else(|| env::var("GITHUB_TOKEN").ok());
    let channel = opts
        .channel
        .as_deref()
        .unwrap_or_else(|| opts.version.as_deref().map(track).unwrap_or(track(VERSION)));
    if !matches!(channel, "stable" | "nightly" | "preview") {
        return Err("Unknown release channel.".into());
    }
    check_update_policy(policy.as_ref().map(|(_, doc)| doc), channel)?;
    let v = if let Some(s) = opts.version {
        checked_version(&s)?;
        s
    } else {
        newest(channel, source, token.as_deref())?
    };
    if track(&v) != channel {
        return Err("The requested version belongs to another channel.".into());
    }
    let links = layout
        .links()?
        .into_iter()
        .map(|link| Ok((layout.target(&link)?, link)))
        .collect::<Result<Vec<_>>>()?;
    let service = crate::service_cli::owned_for_lifecycle(&layout.base)?;
    let service_version = if service {
        crate::service_cli::owned_version(&layout.base)?
    } else {
        None
    };
    let mut current = vec![VERSION];
    current.extend(service_version.as_deref());
    current.extend(
        links
            .iter()
            .filter_map(|(target, _)| target.as_ref()?.parent()?.file_name()?.to_str()),
    );
    if !opts.downgrade
        && let Some(newest) = current.iter().max_by(|a, b| version_cmp(a, b))
        && version_cmp(&v, newest) == Ordering::Less
    {
        return Err(format!("appz-code {v} is older than the installed {newest}. Pass --allow-downgrade to install it anyway.").into());
    }
    if current.iter().all(|&n| n == v) {
        println!("appz-code is already on {v} ({channel}).");
        return Ok(());
    }
    if channel == "preview" && opts.channel.is_none() && !confirm("Install the preview build?")? {
        return Ok(());
    }
    let db = crate::policy_cli::state_directory(layout.base.to_str()).join("statev2.sqlite");
    let target = download(
        layout,
        &v,
        source.unwrap_or(RELEASE_BASE),
        if source.is_none() {
            token.as_deref()
        } else {
            None
        },
        mirror.is_some(),
        &db,
    )?;
    let restart = service
        && service_version.as_deref() != Some(&v)
        && (yes
            || (io::stdin().is_terminal()
                && io::stdout().is_terminal()
                && confirm("Restart the background service and interrupt active sessions?")?));
    let mut switched = Vec::new();
    let activation = (|| -> Result<()> {
        for (old, link) in &links {
            if let Some(old) = old {
                layout.link(link, &target)?;
                switched.push((link, old));
            }
        }
        if service && service_version.as_deref() != Some(&v) {
            crate::service_cli::activate_native(&layout.base, &v, restart)?;
        }
        Ok(())
    })();
    if let Err(e) = activation {
        for (link, old) in switched.into_iter().rev() {
            if layout.target(link)?.as_ref() == Some(&target) {
                layout.link(link, old)?
            }
        }
        return Err(e);
    }
    if service && !restart && service_version.as_deref() != Some(&v) {
        println!(
            "The running service keeps its current version until you run `appz-code service restart`."
        );
    }
    println!("Standalone appz-code {v} is available at {}.", target.display());
    Ok(())
}
