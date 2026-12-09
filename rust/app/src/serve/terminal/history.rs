use super::{Buffer, Key, MAX_HISTORY, Path, PathBuf, Value};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    sync::LazyLock,
};

const MAX_FILENAME: usize = 143;
const LIMIT_LINES: usize = 5_000;
const DEFAULT_TERMINAL: &str = "term-1";

fn logs(dir: &Path) -> PathBuf {
    dir.join("logs").join("terminals")
}

fn encoded(thread: &str) -> String {
    format!("terminal_{}", URL_SAFE_NO_PAD.encode(thread))
}

fn hash(id: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(id.as_bytes()))
}

fn hashed(thread: &str) -> String {
    format!("terminal_sha256.{}", hash(thread))
}

fn legacy(thread: &str) -> Option<String> {
    let safe: String = thread
        .encode_utf16()
        .map(|ch| match ch as u8 as char {
            ch_ascii
                if ch <= 127 && (ch_ascii.is_ascii_alphanumeric() || "._-".contains(ch_ascii)) =>
            {
                ch_ascii
            }
            _ => '_',
        })
        .collect();
    (!safe.to_ascii_lowercase().starts_with("terminal_") && !safe.is_empty())
        .then(|| format!("{safe}.log"))
}

fn names(key: &Key) -> Vec<String> {
    let default = key.1 == DEFAULT_TERMINAL;
    let file = |prefix: String, suffix: String| {
        if default {
            format!("{prefix}.log")
        } else {
            format!("{prefix}_{suffix}.log")
        }
    };
    let encoded = file(encoded(&key.0), URL_SAFE_NO_PAD.encode(&key.1));
    let mut names = Vec::new();
    if encoded.len() > MAX_FILENAME {
        names.push(file(hashed(&key.0), hash(&key.1)));
    }
    if encoded.len() <= 255 {
        names.push(encoded);
    }
    if default && let Some(legacy) = legacy(&key.0).filter(|name| name.len() <= 255) {
        names.push(legacy);
    }
    names
}

pub(super) fn read(dir: &Path, key: &Key) -> Result<String, Value> {
    let root = logs(dir);
    for name in names(key) {
        let path = root.join(name);
        let result = (|| {
            if !fs::symlink_metadata(&path)?.is_file() {
                return Err(io::Error::other("Terminal history is not a regular file"));
            }
            let mut file = File::open(&path)?;
            let start = file.metadata()?.len().saturating_sub(MAX_HISTORY as u64);
            file.seek(SeekFrom::Start(start))?;
            let mut bytes = Vec::new();
            file.take(MAX_HISTORY as u64).read_to_end(&mut bytes)?;
            Ok(replayable(&String::from_utf8_lossy(&bytes)))
        })();
        match result {
            Ok(history) => return Ok(history),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                let mut value = key.error("TerminalHistoryError");
                value["operation"] = "read".into();
                value["cause"] = error.to_string().into();
                return Err(value);
            }
        }
    }
    Ok(String::new())
}

pub(super) fn flush(dir: &Path, key: &Key, buffer: &mut Buffer) {
    if !buffer.history_dirty {
        return;
    }
    let root = logs(dir);
    let result = (|| {
        fs::create_dir_all(&root)?;
        let mut file = tempfile::NamedTempFile::new_in(&root)?;
        file.write_all(replayable(&buffer.history).as_bytes())?;
        file.persist(root.join(&names(key)[0]))?;
        Ok::<_, io::Error>(())
    })();
    match result {
        Ok(()) => buffer.history_dirty = false,
        Err(error) => eprintln!("Could not persist terminal history: {error}"),
    }
}

pub(super) fn delete(dir: &Path, thread: &str, terminal: Option<&str>) {
    let root = logs(dir);
    let remove = |name: &str| {
        if let Err(error) = fs::remove_file(root.join(name))
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("Could not delete terminal history: {error}");
        }
    };
    if let Some(terminal) = terminal {
        names(&Key(thread.into(), terminal.into()))
            .iter()
            .for_each(|name| remove(name));
        return;
    }
    if let Some(name) = legacy(thread).filter(|name| name.len() <= 255) {
        remove(&name);
    }
    let prefixes = [encoded(thread), hashed(thread)];
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some(stem) = name.strip_suffix(".log") else {
                continue;
            };
            if prefixes.iter().any(|prefix| {
                stem == prefix
                    || stem
                        .strip_prefix(prefix)
                        .is_some_and(|tail| tail.starts_with('_'))
            }) {
                remove(name);
            }
        }
    }
}

fn replayable(input: &str) -> String {
    // shortcut: retain text and SGR in cold replay, extend when other terminal modes need restoration.
    // Drop control strings and device queries, including incomplete sequences at the end.
    static TOKENS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
            r"(?s)(?:\x1b\]|\u{009d})[^\x07\x18\x1a\x1b\u{009c}]*(?:\x1b\\|[\x07\x18\x1a\u{009c}]|\z)?",
            r"|(?:\x1b[P^_X]|[\u{0090}\u{0098}\u{009e}\u{009f}])[^\x18\x1a\x1b\u{009c}]*(?:\x1b\\|[\x18\x1a\u{009c}]|\z)?",
            r"|(?P<sgr>\x1b\[[0-9:;]{0,64}m)",
            r"|(?:\x1b\[|\u{009b})[^\x18\x1a\x1b@-\x7e]*[@-\x7e\x18\x1a]?",
            r"|\x1b[ -/]*[0-~]?|[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\u{009f}]"
        )).unwrap()
    });
    let mut output = TOKENS.replace_all(input, "$sgr").into_owned();
    if let Some((index, _)) = output.rmatch_indices('\n').nth(LIMIT_LINES) {
        output.drain(..index + 1);
    }
    if output.contains('\x1b') && !output.ends_with("\x1b[0m") {
        output.push_str("\x1b[0m");
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_removes_queries_and_unfinished_strings() {
        assert_eq!(
            replayable("\x1b[31mred\x1b[6n\n\x1b]52;private\x07text\x1bPunfinished"),
            "\x1b[31mred\ntext\x1b[0m"
        );
    }
}
