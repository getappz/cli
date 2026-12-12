//! Node's `runTerminal`: an agent's terminal sign-in method, run in a PTY whose output the flow
//! shows and whose input arrives through `provider.auth.respond`.
use super::{Error, append};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::Value;
use std::{
    io::{Read, Write},
    path::Path,
    process::Command,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

/// Node's transcript limit, in UTF-16 code units like the contract's `output`.
const OUTPUT: usize = 16_384;
const PRINTED: usize = 4_096;
const PRINTED_LINES: usize = 5;
const MAX_REASON: usize = 500;
const UNAVAILABLE: &str = "The provider sign-in terminal is no longer available.";

pub(super) struct Pty {
    master: Mutex<Box<dyn MasterPty + Send>>,
    input: mpsc::SyncSender<Vec<u8>>,
}

impl Pty {
    /// A `terminal` response: resize first, then write its data.
    pub(super) fn respond(&self, response: &Value) -> Result<(), Error> {
        let unavailable = || ("respond", UNAVAILABLE.to_owned());
        if let Some(size) = response.get("size") {
            let (cols, rows) = (
                size["cols"].as_u64().unwrap_or(0),
                size["rows"].as_u64().unwrap_or(0),
            );
            let size = PtySize {
                cols: cols as u16,
                rows: rows as u16,
                ..PtySize::default()
            };
            self.master
                .lock()
                .unwrap()
                .resize(size)
                .map_err(|_| unavailable())?;
        }
        let data = response["data"].as_str().unwrap_or_default();
        if !data.is_empty() {
            // `binary` data holds one byte per UTF-16 code unit, as in `TerminalWriteInput`.
            let bytes = if response["binary"] == true {
                data.encode_utf16().map(|unit| unit as u8).collect()
            } else {
                data.as_bytes().to_vec()
            };
            self.input.try_send(bytes).map_err(|_| unavailable())?;
        }
        Ok(())
    }
}

/// Drops whole leading characters until `text` fits in `max` UTF-16 code units.
fn keep_last(text: &mut String, max: usize) {
    let mut excess = text.encode_utf16().count().saturating_sub(max);
    if excess == 0 {
        return;
    }
    let cut = text
        .char_indices()
        .find(|(_, c)| {
            let done = excess == 0;
            excess = excess.saturating_sub(c.len_utf16());
            done
        })
        .map_or(text.len(), |(index, _)| index);
    text.drain(..cut);
}

/// Node's `stripVTControlCharacters`: CSI and OSC sequences and other single escapes.
fn strip_vt(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' && c != '\u{9b}' {
            out.push(c);
            continue;
        }
        match if c == '\u{9b}' {
            Some('[')
        } else {
            chars.next()
        } {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Node's `lastPrintedLines`: the last visible lines, cut from the front to fit an error.
fn last_printed_lines(printed: &str) -> String {
    let lines: Vec<String> = strip_vt(printed)
        .split('\n')
        .map(|line| {
            let line = line.trim_end();
            line[line.rfind('\r').map_or(0, |at| at + 1)..]
                .trim()
                .to_owned()
        })
        .filter(|line| !line.is_empty())
        .collect();
    let mut lines = lines[lines.len().saturating_sub(PRINTED_LINES)..].join(" ");
    if lines.encode_utf16().count() <= MAX_REASON {
        return lines;
    }
    keep_last(&mut lines, MAX_REASON - 1);
    format!("…{}", lines.trim_start())
}

/// The agent's command with the method's `args` and `env`, for a PTY.
fn builder(command: &Command, method: &Value, cwd: &Path) -> CommandBuilder {
    let mut builder = CommandBuilder::new(command.get_program());
    builder.args(command.get_args());
    builder.args(
        method["args"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str),
    );
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => builder.env(name, value),
            None => builder.env_remove(name),
        }
    }
    for (name, value) in method["env"].as_object().into_iter().flatten() {
        if let Some(value) = value.as_str() {
            builder.env(name, value);
        }
    }
    builder.cwd(cwd);
    builder
}

/// Runs the login until it exits; `show` gets the PTY once, then each transcript and its offset.
/// Ends early, killing the login, once `active` is false.
pub(super) fn run(
    command: &Command,
    method: &Value,
    cwd: &Path,
    active: &dyn Fn() -> bool,
    mut show: impl FnMut(Option<Arc<Pty>>, &str, usize),
) -> Result<(), Error> {
    let opened = || {
        (
            "start",
            "Could not open the provider sign-in terminal.".to_owned(),
        )
    };
    let pair = native_pty_system()
        .openpty(PtySize {
            cols: 80,
            rows: 24,
            ..PtySize::default()
        })
        .map_err(|_| opened())?;
    let mut reader = pair.master.try_clone_reader().map_err(|_| opened())?;
    let mut writer = pair.master.take_writer().map_err(|_| opened())?;
    let mut child = pair
        .slave
        .spawn_command(builder(command, method, cwd))
        .map_err(|_| opened())?;
    #[cfg(windows)]
    let _job = crate::provider_run::windows::own_process(child.as_raw_handle().unwrap_or_default())
        .map_err(|_| {
            let _ = child.kill();
            opened()
        })?;
    drop(pair.slave);
    let (input, writes) = mpsc::sync_channel::<Vec<u8>>(16);
    // Dropping the writer types Enter and end-of-file on Unix, which a login still waiting takes
    // as an answer. Cancelling drops the flow's sender, so this one holds the writer open until
    // the login is gone.
    let _writer_open = input.clone();
    // fire-and-forget: both end when the PTY closes.
    std::thread::spawn(move || {
        for data in writes {
            if writer.write_all(&data).is_err() {
                break;
            }
        }
    });
    let (output, chunks) = mpsc::channel::<String>();
    let mut cursor_reply = cfg!(windows).then(|| input.clone());
    std::thread::spawn(move || {
        let (mut bytes, mut carry) = ([0; 8192], Vec::new());
        while let Ok(read @ 1..) = reader.read(&mut bytes) {
            carry.extend_from_slice(&bytes[..read]);
            if let Some(reply) = &cursor_reply {
                // ConPTY blocks the login until its startup cursor query is answered, as in
                // `serve::terminal`.
                const CURSOR_QUERY: &[u8] = b"\x1b[6n";
                if carry.len() < CURSOR_QUERY.len() && CURSOR_QUERY.starts_with(&carry) {
                    continue;
                }
                if carry.starts_with(CURSOR_QUERY) {
                    let _ = reply.try_send(b"\x1b[1;1R".to_vec());
                    carry.drain(..CURSOR_QUERY.len());
                }
                cursor_reply = None;
            }
            // Keep a character split across reads for the next one.
            let valid = match std::str::from_utf8(&carry) {
                Ok(_) => carry.len(),
                Err(error) if error.error_len().is_none() => error.valid_up_to(),
                Err(_) => carry.len(),
            };
            let text = String::from_utf8_lossy(&carry[..valid]).into_owned();
            carry.drain(..valid);
            if output.send(text).is_err() {
                break;
            }
        }
    });
    show(
        Some(Arc::new(Pty {
            master: Mutex::new(pair.master),
            input,
        })),
        "",
        0,
    );
    let (mut transcript, mut printed, mut offset) = (String::new(), String::new(), 0);
    let mut take = |mut chunk: String| {
        printed.push_str(&chunk);
        keep_last(&mut printed, PRINTED);
        keep_last(&mut chunk, OUTPUT);
        offset += chunk.encode_utf16().count();
        transcript.push_str(&chunk);
        keep_last(&mut transcript, OUTPUT);
        show(None, &transcript, offset);
    };
    let status = loop {
        if !active() {
            let _ = child.kill();
            return Err(("start", "Sign-in cancelled.".to_owned()));
        }
        if let Some(status) = child.try_wait().map_err(|_| opened())? {
            // Output written just before exit can still be in the PTY.
            while let Ok(chunk) = chunks.recv_timeout(Duration::from_millis(100)) {
                take(chunk);
            }
            break status;
        }
        if let Ok(chunk) = chunks.recv_timeout(Duration::from_millis(50)) {
            take(chunk);
        }
    };
    if status.success() {
        Ok(())
    } else {
        let detail = "The provider login command did not finish successfully.";
        Err(("start", append(detail, &last_printed_lines(&printed))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_lines_drop_escapes_and_redrawn_text() {
        let printed =
            "\x1b[32mone\x1b[0m\r\nspin 1\rspin 2\n\x1b]0;title\x07two\n\nthree\nfour\nfive\nsix\n";
        assert_eq!(last_printed_lines(printed), "two three four five six");
        assert_eq!(
            last_printed_lines("\x1b[32mone\x1b[0m\r\nspin 1\rspin 2\n"),
            "one spin 2"
        );
        let long = "x".repeat(600);
        let cut = last_printed_lines(&long);
        assert!(cut.starts_with('…') && cut.encode_utf16().count() == MAX_REASON);
    }

    // Windows sends nothing when the writer closes, so only Unix can show this.
    #[cfg(unix)]
    #[test]
    fn a_login_reads_nothing_when_the_flow_lets_go_of_the_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let answered = dir.path().join("answered");
        let mut command = Command::new("sh");
        command
            .args(["-c", "read answer; echo \"$answer\" > \"$0\""])
            .arg(&answered);
        let started = std::time::Instant::now();
        let active = || started.elapsed() < Duration::from_secs(2);
        // `show` drops the PTY it is given, as cancelling does.
        let ran = run(&command, &serde_json::json!({}), dir.path(), &active, |_, _, _| {});
        assert!(ran.is_err());
        assert!(!answered.exists(), "the login was sent Enter");
    }

    #[test]
    fn keep_last_counts_utf16_units() {
        let mut text = "a😀b".to_owned();
        keep_last(&mut text, 3);
        assert_eq!(text, "😀b");
        keep_last(&mut text, 2);
        assert_eq!(text, "b");
    }
}
