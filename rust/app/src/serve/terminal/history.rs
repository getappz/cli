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
enum Parser {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    Osc,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    DcsPayload,
    ControlString,
    StringEscape,
}

impl Parser {
    fn in_string(self) -> bool {
        matches!(
            self,
            Self::Osc
                | Self::DcsEntry
                | Self::DcsParam
                | Self::DcsIntermediate
                | Self::DcsPayload
                | Self::ControlString
        )
    }

    fn step(self, byte: u8) -> Self {
        use Parser::*;
        match (self, byte) {
            (StringEscape, b'\\') => Ground,
            (StringEscape, _) => Escape.step(byte),
            (state, 0x1b) if state.in_string() => StringEscape,
            (_, 0x1b) => Escape,
            (_, 0x18 | 0x1a) | (Osc, 7) => Ground,
            (Escape, b'[') => Csi,
            (Escape, b']') => Osc,
            (Escape, b'P') => DcsEntry,
            (Escape, b'^' | b'_' | b'X') => ControlString,
            (DcsEntry | DcsParam, b'0'..=b'9' | b';') | (DcsEntry, b'<'..=b'?') => DcsParam,
            (DcsEntry | DcsParam | DcsIntermediate, b' '..=b'/') => DcsIntermediate,
            (DcsEntry | DcsParam | DcsIntermediate, b'@'..=b'~')
            | (DcsEntry | DcsParam, b':')
            | (DcsParam, b'<'..=b'?')
            | (DcsIntermediate, b'0'..=b'?') => DcsPayload,
            (Escape | EscapeIntermediate, b' '..=b'/') => EscapeIntermediate,
            (Escape | EscapeIntermediate, b'0'..=b'~') | (Csi, b'@'..=b'~') => Ground,
            _ => self,
        }
    }

    fn c1(self, byte: u8) -> Self {
        if matches!(self, Self::Ground | Self::Osc | Self::DcsPayload) {
            return self;
        }
        match byte {
            0x9b => Self::Csi,
            0x9d => Self::Osc,
            0x90 => Self::DcsEntry,
            0x98 | 0x9e | 0x9f => Self::ControlString,
            0x80..=0x9f => Self::Ground,
            _ => self,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Sequence {
    parser: Parser,
    utf8: [u8; 4],
    used: usize,
    width: usize,
}

impl Sequence {
    fn step(&mut self, byte: u8) {
        match byte {
            0..=0x7f => {
                self.used = 0;
                self.parser = self.parser.step(byte);
            }
            0x80..=0xbf if self.used != 0 => {
                self.utf8[self.used] = byte;
                self.used += 1;
                if self.used == self.width {
                    self.used = 0;
                    // Only interpret C1 bytes from valid UTF-8, even across file reads.
                    if std::str::from_utf8(&self.utf8[..self.width]).is_ok() {
                        for &part in &self.utf8[1..self.width] {
                            self.parser = self.parser.c1(part);
                        }
                    }
                }
            }
            0xc2..=0xf4 => {
                self.utf8[0] = byte;
                self.used = 1;
                self.width = match byte {
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
            }
            _ => self.used = 0,
        }
    }

    pub(super) fn advance(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.step(byte);
        }
    }

    pub(super) fn ground_offset(mut self, bytes: &[u8]) -> usize {
        for (index, &byte) in bytes.iter().enumerate() {
            if self.parser == Parser::Ground
                || byte == 0x1b
                    && (!self.parser.in_string()
                        || bytes.get(index + 1).is_some_and(|&next| next != b'\\'))
            {
                return index;
            }
            self.step(byte);
        }
        bytes.len()
    }
}

fn display_history(input: &str) -> String {
    use Parser::*;

    let mut output = String::with_capacity(input.len());
    let mut token = String::new();
    let mut state = Ground;
    for ch in input.chars() {
        if state == StringEscape && ch != '\\' {
            // A new escape ends an OSC and dispatches it unless it cancels.
            if token.starts_with("\x1b]") && !matches!(ch, '\x18' | '\x1a') {
                token.pop();
                token.push('\x07');
                if display_control(&token) {
                    output.push_str(&token);
                }
            }
            token.clear();
            token.push('\x1b');
            state = Escape;
        }
        if state == Ground && ch != '\x1b' {
            if !ch.is_ascii_control() || matches!(ch, '\x08'..='\x0f') {
                output.push(ch);
            }
            continue;
        }

        if !ch.is_ascii() && state == DcsPayload {
            continue;
        }
        if !ch.is_ascii() && state != Osc {
            // Ghostty reads UTF-8 bytewise outside ground and OSC. Continuations
            // can abandon the old control, dispatch a C1, or start a new control.
            let mut utf8 = [0; 4];
            for &byte in &ch.encode_utf8(&mut utf8).as_bytes()[1..] {
                if state == Ground {
                    output.push('\u{fffd}');
                } else if state == Osc {
                    token.push('\u{fffd}');
                } else if byte < 0xa0 && state != DcsPayload {
                    token.clear();
                    state = state.c1(byte);
                    match byte {
                        0x84 | 0x85 | 0x88 | 0x8d => {
                            output.push('\x1b');
                            output.push(char::from(byte - 0x40));
                        }
                        0x9b => token.push_str("\x1b["),
                        0x9d => token.push_str("\x1b]"),
                        _ => {}
                    }
                }
            }
            continue;
        }

        let next = if ch.is_ascii() {
            state.step(ch as u8)
        } else {
            Osc
        };
        if next == Escape && ch == '\x1b' {
            token.clear();
        }
        if matches!(state, Csi | Escape | EscapeIntermediate) && matches!(ch, '\x08'..='\x0f') {
            output.push(ch);
        }
        if !ch.is_ascii_control() || ch == '\x1b' || (state == Osc && ch == '\x07') {
            token.push(ch);
        }
        if next == Ground {
            if !matches!(ch, '\x18' | '\x1a') && display_control(&token) {
                output.push_str(&token);
            }
            token.clear();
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
            || matches!(last, b'J' | b'K')
                && body
                    .strip_prefix(b"?")
                    .is_some_and(|b| b.iter().all(u8::is_ascii_digit))
            || *last == b'q'
                && body
                    .strip_suffix(b"\"")
                    .is_some_and(|b| b.iter().all(u8::is_ascii_digit))
            || matches!(last, b'@' | b'A')
                && body
                    .strip_suffix(b" ")
                    .is_some_and(|b| b.iter().all(u8::is_ascii_digit))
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
    {
        let (command, data) = content.split_once(';').unwrap_or((content, ""));
        if command == "104" {
            return data.bytes().all(|b| b.is_ascii_digit() || b == b';');
        }
        if !content.contains(';') {
            return false;
        }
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
        ] | [0x1b, b'#', b'8']
            | [0x1b, b'(' | b')' | b'*' | b'+', b'0' | b'A' | b'B']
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
    let mut state = Sequence::default();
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
            display_history("A\x1b]0;cancelled\x18B\x1b]0;interrupted\x1b\x1b[2JC\x1b]11;?\x1b[2K"),
            "AB\x1b]0;interrupted\x07\x1b[2JC\x1b[2K"
        );
    }

    #[test]
    fn preserves_uncommon_display_setters_without_replaying_queries() {
        let display = "\x1b[1\"qA\x1b[0\"qB\x1b[?2J\x1b[2 @\x1b[1 A\x1b#8\
                       \x1b]4;2;#aaff00\x07\x1b]104;2\x07\x1b]11;rgb:a/b/c\x07";
        let history = format!("{display}\x1b]4;2;?\x07\x1b]52;c;clipboard\x07\x1b[18t");
        assert_eq!(display_history(&history), display);
    }

    #[test]
    fn replays_visible_effects_of_malformed_ghostty_controls() {
        assert_eq!(
            display_history("A\x1b[3\n;4HX\x1b[5\nnY\x1b[1\r\x18Z\x1b[1\n\x1b[2C\x1b[3\n"),
            "A\n\x1b[3;4HX\nY\rZ\n\x1b[2C\n"
        );
        assert_eq!(
            display_history(
                "A\x1b[1\u{9b}2Jvisible\x1bP1$q😀hidden\x1b\\\
                 \x1bP1$😀text\x1b[1\u{9d}0;title\x07B\
                 \x1b]0;hi\u{9c}world\x07C\u{9b}4m"
            ),
            "A\x1b[2Jvisibletext\x1b]0;title\x07B\x1b]0;hi\u{9c}world\x07C\u{9b}4m"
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

        // The file cut splits the UTF-8 character that replaces a CSI with an OSC.
        let path = logs(dir.path()).join(&names(&key)[0]);
        let payload = "hidden".repeat(100);
        let tail = "x".repeat(MAX_HISTORY - payload.len() - "\u{9d}\x07visible".len() + 1);
        fs::write(path, format!("\x1b[\u{9d}{payload}\x07visible{tail}")).unwrap();
        assert_eq!(read(dir.path(), &key).unwrap(), format!("visible{tail}"));
    }
}
