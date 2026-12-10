use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use url::Url;

const MAX_ARCHIVE: u64 = 1024 * 1024 * 1024;
const MAX_UNPACKED: u64 = 4 * MAX_ARCHIVE;
const MAX_ENTRIES: usize = 100_000;

pub(super) fn checked_path(path: &Path) -> Option<PathBuf> {
    let mut result = PathBuf::new();
    let path = path.to_str()?;
    if path.starts_with('/') || path.is_empty() {
        return None;
    }
    for name in path.trim_end_matches('/').split('/') {
        if name == "." {
            continue;
        }
        let stem = name.split('.').next()?.trim_end().to_ascii_uppercase();
        let reserved = matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
        if name.is_empty()
            || name.ends_with([' ', '.'])
            || reserved
            || name
                .chars()
                .any(|ch| ch.is_control() || "\\:<>\"|?*".contains(ch))
        {
            return None;
        }
        result.push(name);
    }
    Some(result)
}

pub(super) fn install(
    destination: &Path,
    executable: &Path,
    entry: &serde_json::Value,
    active: &impl Fn() -> bool,
) -> Result<(), String> {
    let mut url = entry["archive"]
        .as_str()
        .and_then(|url| Url::parse(url).ok())
        .ok_or("Invalid ACP Registry archive URL")?;
    let archive_path = url.path().to_ascii_lowercase();
    let digest = match entry.get("sha256") {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .filter(|hash| {
                    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .ok_or("Invalid ACP Registry archive checksum")?,
        ),
    };
    let parent = destination
        .parent()
        .ok_or("Invalid ACP Registry installation directory")?;
    fs::create_dir_all(parent).map_err(|_| "Could not prepare ACP Registry installation")?;
    let staging =
        tempfile::tempdir_in(parent).map_err(|_| "Could not stage ACP Registry installation")?;
    let unpacked = staging.path().join("unpacked");
    fs::create_dir(&unpacked).map_err(|_| "Could not stage ACP Registry installation")?;
    let download = staging.path().join("download");
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(120))
        .build();
    let mut response = None;
    for _ in 0..6 {
        ensure_active(active)?;
        if url.scheme() != "https"
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("ACP Registry archive requires an HTTPS URL without credentials".into());
        }
        let fetched = agent
            .get(url.as_str())
            .call()
            .map_err(|_| "Could not download ACP Registry archive")?;
        if (300..400).contains(&fetched.status()) {
            url = fetched
                .header("Location")
                .and_then(|target| url.join(target).ok())
                .ok_or("Invalid ACP Registry archive redirect")?;
        } else if fetched.status() == 200 {
            response = Some(fetched);
            break;
        } else {
            return Err("Could not download ACP Registry archive".into());
        }
    }
    let response = response.ok_or("Too many ACP Registry archive redirects")?;
    save(response.into_reader(), &download, digest, active)?;
    extract(&download, &archive_path, &unpacked, executable, active).map_err(|_| {
        if active() {
            "Invalid ACP Registry archive"
        } else {
            crate::provider_run::CANCELED
        }
    })?;
    let installed = unpacked.join(executable);
    if !installed.is_file() {
        return Err("ACP Registry archive is missing its executable".into());
    }
    set_executable(&installed, true)
        .map_err(|_| "Could not set ACP Registry executable permissions")?;
    ensure_active(active)?;
    if fs::rename(&unpacked, destination).is_err() && !destination.join(executable).is_file() {
        return Err("Could not publish ACP Registry installation".into());
    }
    Ok(())
}

fn ensure_active(active: &impl Fn() -> bool) -> Result<(), String> {
    if active() {
        Ok(())
    } else {
        Err(crate::provider_run::CANCELED.into())
    }
}

fn save(
    mut reader: impl Read,
    path: &Path,
    digest: Option<&str>,
    active: &impl Fn() -> bool,
) -> Result<(), String> {
    let mut file = File::create(path).map_err(|_| "Could not stage ACP Registry archive")?;
    let mut hash = Sha256::new();
    let mut total = 0;
    let mut buffer = [0; 64 * 1024];
    loop {
        ensure_active(active)?;
        let size = reader
            .read(&mut buffer)
            .map_err(|_| "Could not read ACP Registry archive")?;
        if size == 0 {
            break;
        }
        total += size as u64;
        if total > MAX_ARCHIVE {
            return Err("ACP Registry archive exceeds its size limit".into());
        }
        hash.update(&buffer[..size]);
        file.write_all(&buffer[..size])
            .map_err(|_| "Could not save ACP Registry archive")?;
    }
    if digest
        .is_some_and(|expected| !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(expected))
    {
        return Err("ACP Registry archive checksum mismatch".into());
    }
    Ok(())
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid ACP Registry archive entry",
    )
}

pub(crate) fn extract(
    download: &Path,
    archive_path: &str,
    root: &Path,
    executable: &Path,
    active: &impl Fn() -> bool,
) -> io::Result<()> {
    let file = File::open(download)?;
    let mut remaining = MAX_UNPACKED;
    let tar_stream: Box<dyn Read> =
        if archive_path.ends_with(".tgz") || archive_path.ends_with(".tar.gz") {
            Box::new(flate2::read::MultiGzDecoder::new(file))
        } else if archive_path.ends_with(".tbz2") || archive_path.ends_with(".tar.bz2") {
            Box::new(bzip2::read::MultiBzDecoder::new(file))
        } else if archive_path.ends_with(".zip") {
            let mut zip = zip::ZipArchive::new(file)?;
            if zip.len() > MAX_ENTRIES {
                return Err(invalid());
            }
            for index in 0..zip.len() {
                let mut entry = zip.by_index(index)?;
                let directory = entry.is_dir();
                let mode = entry.unix_mode().unwrap_or_default();
                if entry.is_symlink() || !matches!(mode & 0o170000, 0 | 0o100000 | 0o040000) {
                    return Err(invalid());
                }
                let path =
                    root.join(checked_path(Path::new(entry.name()?.as_ref())).ok_or_else(invalid)?);
                if directory {
                    fs::create_dir_all(&path)?;
                } else {
                    write_entry(&path, &mut entry, &mut remaining, active)?;
                    set_executable(&path, mode & 0o111 != 0)?;
                }
            }
            return Ok(());
        } else {
            let path = root.join(executable);
            return write_entry(&path, file, &mut remaining, active);
        };
    // Bound tar metadata and padding as well as the bytes copied into files.
    let mut archive = tar::Archive::new(tar_stream.take(MAX_UNPACKED + MAX_ARCHIVE));
    for (index, entry) in archive.entries()?.enumerate() {
        if index >= MAX_ENTRIES || !active() {
            return Err(invalid());
        }
        let mut entry = entry?;
        let path = root.join(checked_path(&entry.path()?).ok_or_else(invalid)?);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            fs::create_dir_all(&path)?;
        } else if kind.is_file() {
            let executable = entry.header().mode()? & 0o111 != 0;
            write_entry(&path, &mut entry, &mut remaining, active)?;
            set_executable(&path, executable)?;
        } else {
            return Err(invalid());
        }
    }
    Ok(())
}

fn write_entry(
    path: &Path,
    mut input: impl Read,
    remaining: &mut u64,
    active: &impl Fn() -> bool,
) -> io::Result<()> {
    fs::create_dir_all(path.parent().ok_or_else(invalid)?)?;
    let mut output = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut buffer = [0; 64 * 1024];
    loop {
        if !active() {
            return Err(invalid());
        }
        let size = input.read(&mut buffer)?;
        if size == 0 {
            return Ok(());
        }
        *remaining = remaining.checked_sub(size as u64).ok_or_else(invalid)?;
        output.write_all(&buffer[..size])?;
    }
}

fn set_executable(_path: &Path, _executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    if _executable {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(_path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_checks_checksum_and_extracts_regular_files_only() {
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().join("fixture.tgz");
        assert!(save(&b"invalid"[..], &path, Some(&"0".repeat(64)), &|| true).is_err());
        let output = storage.path().join("output");
        fs::create_dir(&output).unwrap();
        let write = |unsafe_link| {
            let file = File::create(&path).unwrap();
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
                file,
                flate2::Compression::fast(),
            ));
            let mut executable = tar::Header::new_gnu();
            executable.set_mode(0o755);
            executable.set_size(7);
            executable.set_cksum();
            tar.append_data(&mut executable, "./bin/agent", &b"fixture"[..])
                .unwrap();
            if unsafe_link {
                let mut link = tar::Header::new_gnu();
                link.set_entry_type(tar::EntryType::Symlink);
                link.set_size(0);
                tar.append_link(&mut link, "escape", "../outside").unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        };
        write(false);
        extract(
            &path,
            "/release.tgz",
            &output,
            Path::new("bin/agent"),
            &|| true,
        )
        .unwrap();
        assert_eq!(fs::read(output.join("bin/agent")).unwrap(), b"fixture");
        let unsafe_output = storage.path().join("unsafe");
        fs::create_dir(&unsafe_output).unwrap();
        write(true);
        assert!(
            extract(
                &path,
                "/release.tgz",
                &unsafe_output,
                Path::new("bin/agent"),
                &|| true
            )
            .is_err()
        );
        assert!(!unsafe_output.join("escape").exists());
    }
}
