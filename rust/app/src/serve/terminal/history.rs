use super::{Buffer, Key, MAX_HISTORY, Path, PathBuf, Value};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
};

const MAX_FILENAME: usize = 143;
const LIMIT_LINES: usize = 5_000;
const DEFAULT_TERMINAL: &str = "term-1";
const INPUT_RESET: &str = concat!(
    "\x1b[?1049h\x1b[<100u\x1b[=0;1u\x1b[?1049l",
    "\x1b[?1;9;66;67;1000;1002;1003;1004;1005;1006;1015;2004l",
    "\x1b[?25;1035;1036h\x1b[<100u\x1b[=0;1u\x1b[>4m",
);
const RESET_BUDGET: usize = INPUT_RESET.len() + "\x1b7\x1b[?1049l".len();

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
            let mut skip = file.metadata()?.len().saturating_sub(MAX_HISTORY as u64);
            let mut state = Sequence::default();
            let mut chunk = [0; 16 * 1024];
            while skip != 0 {
                let limit = skip.min(chunk.len() as u64) as usize;
                let count = file.read(&mut chunk[..limit])?;
                if count == 0 {
                    break;
                }
                skip -= count as u64;
                state.advance(&chunk[..count]);
            }
            let mut bytes = Vec::new();
            file.take(MAX_HISTORY as u64).read_to_end(&mut bytes)?;
            let start = state.ground_offset(&bytes);
            let start = start
                + bytes[start..]
                    .iter()
                    .take_while(|byte| **byte & 0xc0 == 0x80)
                    .count();
            Ok(cold_replay(&String::from_utf8_lossy(&bytes[start..])))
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
        let history = display_history(buffer.history_tail(MAX_HISTORY));
        file.write_all(bounded(&history, 0).as_bytes())?;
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

#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum Sequence {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    Osc,
    String,
    StringEscape,
}

impl Sequence {
    fn step(self, byte: u8) -> Self {
        use Sequence::*;
        match (self, byte) {
            (StringEscape, b'\\') => Ground,
            (StringEscape, _) => Escape.step(byte),
            (Osc | String, 0x1b) => StringEscape,
            (_, 0x1b) => Escape,
            (_, 0x18 | 0x1a) | (Osc, 7) => Ground,
            (Escape, b'[') => Csi,
            (Escape, b']') => Osc,
            (Escape, b'P' | b'^' | b'_' | b'X') => String,
            (Escape | EscapeIntermediate, b' '..=b'/') => EscapeIntermediate,
            (Escape | EscapeIntermediate, b'0'..=b'~') | (Csi, b'@'..=b'~') => Ground,
            _ => self,
        }
    }

    pub(super) fn advance(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            *self = self.step(byte);
        }
    }

    pub(super) fn ground_offset(mut self, bytes: &[u8]) -> usize {
        for (index, &byte) in bytes.iter().enumerate() {
            if self == Self::Ground
                || byte == 0x1b
                    && (!matches!(self, Self::Osc | Self::String)
                        || bytes.get(index + 1).is_some_and(|&next| next != b'\\'))
            {
                return index;
            }
            self = self.step(byte);
        }
        bytes.len()
    }
}

fn display_history(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut state = Sequence::Ground;
    let mut start = 0;
    for (index, ch) in input.char_indices() {
        let byte = if ch.is_ascii() { ch as u8 } else { 0xff };
        let next = state.step(byte);
        if state == Sequence::Ground && next == Sequence::Ground {
            if !ch.is_control() || matches!(ch, '\x08'..='\x0f') {
                output.push(ch);
            }
        } else if byte == 0x1b && next == Sequence::Escape {
            start = index;
        } else if state == Sequence::StringEscape && byte != b'\\' {
            start = index - 1;
        }
        if state != Sequence::Ground && next == Sequence::Ground {
            let token = &input[start..index + ch.len_utf8()];
            if display_control(token) {
                output.push_str(token);
            }
        }
        state = next;
    }
    output
}

// Keep display setters and input modes that the cold replay suffix resets. Device
// queries and side effects such as clipboard writes, window operations and printing stay out.
fn display_control(token: &str) -> bool {
    if let Some(csi) = token.strip_prefix("\x1b[") {
        let Some((last, body)) = csi.as_bytes().split_last() else {
            return false;
        };
        let numeric = |byte: &u8| byte.is_ascii_digit() || matches!(byte, b';' | b':');
        if body.iter().all(numeric) {
            return b"@ABCDEFGHIJKLMPSTXZ`abdefghlmrsu".contains(last)
                && (*last != b'T' || body.iter().all(u8::is_ascii_digit));
        }
        if let Some(modes) = body.strip_prefix(b"?")
            && matches!(last, b'h' | b'l')
        {
            const MODES: &[u16] = &[
                1, 5, 6, 7, 9, 12, 25, 45, 47, 66, 67, 69, 1000, 1002, 1003, 1004, 1005, 1006,
                1015, 1035, 1036, 1047, 1048, 1049, 2004,
            ];
            return std::str::from_utf8(modes).is_ok_and(|modes| {
                modes.split(';').all(|mode| {
                    mode.bytes().all(|byte| byte.is_ascii_digit())
                        && mode.parse().is_ok_and(|mode| MODES.contains(&mode))
                })
            });
        }
        return matches!((body, last), (b"!", b'p') | (b"\"", b'p'))
            || *last == b'q'
                && body
                    .strip_suffix(b" ")
                    .is_some_and(|b| b.iter().all(numeric))
            || *last == b'u'
                && matches!(body.first(), Some(b'>' | b'<' | b'='))
                && body[1..].iter().all(numeric)
            || *last == b'm'
                && (body == b">4"
                    || body
                        .strip_prefix(b">4;")
                        .is_some_and(|b| b.iter().all(numeric)));
    }
    if let Some(osc) = token.strip_prefix("\x1b]")
        && let Some(content) = osc
            .strip_suffix('\x07')
            .or_else(|| osc.strip_suffix("\x1b\\"))
        && let Some((command, data)) = content.split_once(';')
        && !data.chars().any(char::is_control)
    {
        return matches!(command, "0" | "1" | "2" | "8")
            || command == "4" && !data.contains('?')
            || matches!(command, "10" | "11" | "12")
                && !data.contains(['?', ';'])
                && !data.strip_prefix("rgb:").is_some_and(|rgb| {
                    rgb.len() == 14
                        && rgb.split('/').all(|part| {
                            part.len() == 4 && part.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                });
    }
    matches!(
        token.as_bytes(),
        [
            0x1b,
            b'7' | b'8' | b'D' | b'E' | b'H' | b'M' | b'=' | b'>' | b'c'
        ] | [0x1b, b'(' | b')' | b'*' | b'+', b'0' | b'A' | b'B']
    )
}

fn bounded(history: &str, reserve: usize) -> &str {
    let limit = LIMIT_LINES - usize::from(reserve > 0 || !history.ends_with('\n'));
    let line_start = history
        .rmatch_indices('\n')
        .nth(limit)
        .map_or(0, |(i, _)| i + 1);
    let byte_start = history.len().saturating_sub(MAX_HISTORY - reserve);
    let start = history.ceil_char_boundary(line_start.max(byte_start));
    let mut state = Sequence::Ground;
    state.advance(&history.as_bytes()[..start]);
    let start = start + state.ground_offset(&history.as_bytes()[start..]);
    &history[history.ceil_char_boundary(start)..]
}

fn cold_replay(input: &str) -> String {
    let display = display_history(input);
    let reserve = if display.contains('\x1b') {
        RESET_BUDGET
    } else {
        0
    };
    let history = bounded(&display, reserve);
    if !history.contains('\x1b') {
        return history.to_owned();
    }
    let mut alternate = None;
    for (index, _) in history.match_indices('\x1b') {
        let rest = &history[index + 1..];
        if rest.starts_with('c') {
            alternate = None;
        }
        if let Some(csi) = rest.strip_prefix("[?")
            && let Some(end) = csi.find(|ch: char| !ch.is_ascii_digit() && ch != ';')
        {
            for mode in csi[..end]
                .split(';')
                .filter_map(|mode| mode.parse::<u16>().ok())
            {
                if matches!(mode, 47 | 1047 | 1049) {
                    match csi.as_bytes()[end] {
                        b'h' => {
                            alternate.get_or_insert(mode);
                        }
                        b'l' => alternate = None,
                        _ => {}
                    }
                }
            }
        }
    }
    let mut result = history.to_owned();
    if let Some(mode) = alternate {
        result.push_str(&format!("\x1b7\x1b[?{mode}l"));
    }
    result.push_str(INPUT_RESET);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_removes_queries_and_unfinished_strings() {
        for unfinished in [
            "\x1b",
            "\x1b[5",
            "\x1b]0;title",
            "\x1bPunfinished\x1b",
            "\x1b_abc",
        ] {
            let history = format!(
                "\x1b[31mred\x1b[6n\x1b[?2004$p\x1b[>q\x1b[?u\x1bZ\n\x1b]52;private\x07\x1b]11;?\x07text{unfinished}"
            );
            assert_eq!(
                cold_replay(&history),
                format!("\x1b[31mred\ntext{INPUT_RESET}")
            );
        }
        assert_eq!(
            display_history("A\x1b]0;cancelled\x18B\x1b]0;interrupted\x1b\x1b[2JC"),
            "AB\x1b[2JC"
        );
    }

    #[test]
    fn trims_at_control_and_utf8_boundaries_before_reserving_reset() {
        let input = format!(
            "{}\x1b[3H{}",
            "é".repeat(MAX_HISTORY / 2),
            "x".repeat(RESET_BUDGET)
        );
        let replay = cold_replay(&input);
        assert!(replay.len() <= MAX_HISTORY);
        assert!(replay.starts_with('é'));
        assert!(replay.ends_with(INPUT_RESET));

        let dir = tempfile::tempdir().unwrap();
        let key = Key("history-test".into(), DEFAULT_TERMINAL.into());
        let mut buffer = Buffer::default();
        buffer.output(&key, "\x1b]0;");
        buffer.output(&key, &"x".repeat(MAX_HISTORY));
        assert_eq!(buffer.history_tail(MAX_HISTORY), "");
        buffer.output(&key, "\x07\x1b[2Jvisible");
        assert_eq!(buffer.history_tail(MAX_HISTORY), "\x1b[2Jvisible");
        flush(dir.path(), &key, &mut buffer);
        assert_eq!(
            read(dir.path(), &key).unwrap(),
            format!("\x1b[2Jvisible{INPUT_RESET}")
        );
    }
}
