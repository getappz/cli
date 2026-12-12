use std::fs;
use std::io::{self, Write};
use std::path::Path;
use tempfile::NamedTempFile;
use uuid::Uuid;

fn read(path: &Path) -> io::Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => {
            let value = String::from_utf8_lossy(&bytes);
            // Match JavaScript trim on existing identity files.
            let id = value
                .trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}');
            Ok((!id.is_empty()).then(|| id.to_owned()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("read {}: {error}", path.display()),
        )),
    }
}

fn publish(source: &Path, destination: &Path) -> io::Result<()> {
    match fs::hard_link(source, destination) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result.map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("link {}: {error}", destination.display()),
            )
        }),
    }
}

pub fn load(path: &Path) -> io::Result<String> {
    if let Some(id) = read(path)? {
        return Ok(id);
    }
    let directory = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut candidate = NamedTempFile::new_in(directory)?;
    writeln!(candidate, "{}", Uuid::new_v4())?;
    let candidate = candidate.into_temp_path();
    publish(&candidate, path)?;
    if let Some(id) = read(path)? {
        return Ok(id);
    }
    // Rust and Node initializers share the recovery file to elect one winner for a blank ID.
    let mut recovery = path.as_os_str().to_owned();
    recovery.push(".recovery");
    let recovery = Path::new(&recovery);
    publish(&candidate, recovery)?;
    let id =
        read(recovery)?.ok_or_else(|| io::Error::other("empty environment ID recovery file"))?;
    let mut replacement = NamedTempFile::new_in(directory)?;
    writeln!(replacement, "{id}")?;
    replace(replacement.into_temp_path(), path, || {
        Ok(read(path)?.as_deref() == Some(id.as_str()))
    })?;
    Ok(id)
}

/// Renames `temp` over `path`, unless `done` reports that someone else already has.
pub fn replace(
    mut temp: tempfile::TempPath,
    path: &Path,
    done: impl Fn() -> io::Result<bool>,
) -> io::Result<()> {
    for attempt in 0.. {
        if done()? {
            break;
        }
        match temp.persist(path) {
            Ok(()) => break,
            // Windows may deny a replace for as long as a reader has the file open.
            Err(error)
                if cfg!(windows)
                    && matches!(error.error.raw_os_error(), Some(5 | 32))
                    && attempt < 7 =>
            {
                temp = error.path;
                std::thread::sleep(std::time::Duration::from_millis(10 << attempt));
            }
            Err(error) => {
                return Err(io::Error::new(
                    error.error.kind(),
                    format!("replace {}: {}", path.display(), error.error),
                ));
            }
        }
    }
    Ok(())
}
