//! Buffered, size-rotated NDJSON file, as Node's `makeTraceSink` and `makeAsyncRotatingFileSink`.
//! Node's `.rotating.json` crash journal is not ported.

use regex::Regex;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// A flush starts at once when this many records are waiting.
const FLUSH_THRESHOLD: usize = 256;
const MIN_BUFFER_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct Settings {
    pub path: PathBuf,
    pub max_bytes: u64,
    pub max_files: u32,
    pub batch_window: Duration,
}

// WebSocket tickets and their DPoP proofs ride in URL queries and stay valid after the request.
static URL_CREDENTIALS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(^|[?&"\s])(wsTicket|dpop)=[^&#"\\\s]*"#).unwrap());

pub(super) fn redact(text: &str) -> std::borrow::Cow<'_, str> {
    URL_CREDENTIALS.replace_all(text, "${1}${2}=<redacted>")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// The active file and its numbered backups: `.1` is the newest, `.<max_files>` the oldest.
struct Rotating {
    path: PathBuf,
    max_bytes: u64,
    max_files: u32,
    size: u64,
}

impl Rotating {
    fn open(settings: &Settings) -> io::Result<Self> {
        if settings.max_bytes < 1 || settings.max_files < 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "trace limits must be at least 1",
            ));
        }
        if let Some(dir) = settings.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let mut file = Self {
            path: settings.path.clone(),
            max_bytes: settings.max_bytes,
            max_files: settings.max_files,
            size: 0,
        };
        file.prune_overflow();
        file.size = file.current_size();
        Ok(file)
    }

    fn backup(&self, index: u32) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{index}"));
        name.into()
    }

    fn current_size(&self) -> u64 {
        fs::metadata(&self.path).map_or(0, |meta| meta.len())
    }

    /// Removes `<file>.<n>` for every `n` above the limit, left by a larger earlier setting.
    fn prune_overflow(&self) {
        let (Some(dir), Some(base)) = (self.path.parent(), self.path.file_name()) else {
            return;
        };
        let prefix = format!("{}.", base.to_string_lossy());
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(suffix) = name.strip_prefix(&prefix) else {
                continue;
            };
            let canonical = suffix
                .parse::<u64>()
                .ok()
                .filter(|n| n.to_string() == suffix);
            if canonical.is_some_and(|n| n > u64::from(self.max_files)) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn rotate(&self) -> io::Result<()> {
        if !self.path.exists() {
            return Ok(());
        }
        let oldest = self.backup(self.max_files);
        if oldest.is_dir() {
            fs::remove_dir_all(&oldest)?;
        } else if oldest.exists() {
            fs::remove_file(&oldest)?;
        }
        for index in (1..self.max_files).rev() {
            let source = self.backup(index);
            if source.exists() {
                fs::rename(source, self.backup(index + 1))?;
            }
        }
        fs::rename(&self.path, self.backup(1))
    }

    fn write(&mut self, chunk: &[u8]) -> io::Result<()> {
        let result = (|| {
            if self.size > 0 && self.size + chunk.len() as u64 > self.max_bytes {
                self.size = 0;
                self.rotate()?;
            }
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?
                .write_all(chunk)
        })();
        match result {
            Ok(()) => self.size += chunk.len() as u64,
            Err(_) => self.size = self.current_size(),
        }
        result
    }
}

#[derive(Default)]
struct Buffer {
    lines: Vec<String>,
    bytes: usize,
    requested: bool,
    closed: bool,
}

struct Shared {
    buffer: Mutex<Buffer>,
    wake: Condvar,
    file: Mutex<Rotating>,
    max_bytes: usize,
    max_buffer_bytes: usize,
    window: Duration,
}

impl Shared {
    /// Writes what is buffered, in chunks that each fit one file. A failed write drops its batch
    /// so a broken disk cannot grow a backlog.
    fn flush(&self) {
        let mut file = lock(&self.file);
        let lines = {
            let mut buffer = lock(&self.buffer);
            buffer.bytes = 0;
            std::mem::take(&mut buffer.lines)
        };
        let mut rest = lines.as_slice();
        while !rest.is_empty() {
            let mut count = 1;
            let mut bytes = rest[0].len();
            while count < rest.len() && bytes + rest[count].len() <= self.max_bytes {
                bytes += rest[count].len();
                count += 1;
            }
            if file.write(rest[..count].concat().as_bytes()).is_err() {
                return;
            }
            rest = &rest[count..];
        }
    }
}

pub(super) struct Sink {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Sink {
    pub(super) fn open(settings: &Settings) -> io::Result<Self> {
        let file = Rotating::open(settings)?;
        let max_bytes = usize::try_from(settings.max_bytes).unwrap_or(usize::MAX);
        let shared = Arc::new(Shared {
            buffer: Mutex::default(),
            wake: Condvar::new(),
            file: Mutex::new(file),
            max_bytes,
            max_buffer_bytes: max_bytes.max(MIN_BUFFER_BYTES),
            window: settings.batch_window,
        });
        let worker = {
            let shared = shared.clone();
            // Joined by `close`.
            thread::Builder::new()
                .name("trace-sink".into())
                .spawn(move || {
                    loop {
                        let closed = {
                            let buffer = lock(&shared.buffer);
                            let (mut buffer, _) = shared
                                .wake
                                .wait_timeout_while(buffer, shared.window, |b| {
                                    !b.requested && !b.closed
                                })
                                .unwrap_or_else(|error| error.into_inner());
                            buffer.requested = false;
                            buffer.closed
                        };
                        shared.flush();
                        if closed {
                            break;
                        }
                    }
                })?
        };
        Ok(Self {
            shared,
            worker: Mutex::new(Some(worker)),
        })
    }

    /// Queues one record. A record over the file limit, or past a full buffer, is dropped.
    pub(super) fn push(&self, record: &serde_json::Value) {
        let Ok(text) = serde_json::to_string(record) else {
            return;
        };
        let line = format!("{}\n", redact(&text));
        if line.len() > self.shared.max_bytes {
            return;
        }
        let mut buffer = lock(&self.shared.buffer);
        if buffer.bytes + line.len() > self.shared.max_buffer_bytes {
            return;
        }
        buffer.bytes += line.len();
        buffer.lines.push(line);
        if buffer.lines.len() >= FLUSH_THRESHOLD {
            buffer.requested = true;
            self.shared.wake.notify_one();
        }
    }

    /// Writes everything queued, then stops the background flusher.
    pub(super) fn close(&self) {
        {
            let mut buffer = lock(&self.shared.buffer);
            buffer.closed = true;
            self.shared.wake.notify_one();
        }
        if let Some(worker) = lock(&self.worker).take() {
            let _ = worker.join();
        }
        self.shared.flush();
    }

    #[cfg(test)]
    fn buffered(&self) -> usize {
        lock(&self.shared.buffer).lines.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use std::time::Instant;

    fn settings(dir: &Path, max_bytes: u64, max_files: u32, window_ms: u64) -> Settings {
        Settings {
            path: dir.join("logs").join("server.trace.ndjson"),
            max_bytes,
            max_files,
            batch_window: Duration::from_millis(window_ms),
        }
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn rotation_numbers_backups_from_newest_and_deletes_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path(), 10, 2, 60_000);
        let mut file = Rotating::open(&settings).unwrap();
        for chunk in ["aaaaaaaa\n", "bbbbbbbb\n", "cccccccc\n", "dddddddd\n"] {
            file.write(chunk.as_bytes()).unwrap();
        }
        let path = &settings.path;
        assert_eq!(read(path), "dddddddd\n");
        assert_eq!(read(&file.backup(1)), "cccccccc\n");
        assert_eq!(read(&file.backup(2)), "bbbbbbbb\n");
        assert!(!file.backup(3).exists(), "aaaaaaaa fell off the end");
    }

    #[test]
    fn startup_prunes_backups_above_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path(), 100, 2, 60_000);
        fs::create_dir_all(settings.path.parent().unwrap()).unwrap();
        let name = |suffix: &str| {
            let mut name = settings.path.clone().into_os_string();
            name.push(suffix);
            PathBuf::from(name)
        };
        for suffix in [".1", ".2", ".3", ".4", ".01", ".x", ".3.tmp"] {
            fs::write(name(suffix), "old").unwrap();
        }
        Rotating::open(&settings).unwrap();
        for kept in [".1", ".2", ".01", ".x", ".3.tmp"] {
            assert!(name(kept).exists(), "{kept} is not an overflow backup");
        }
        for pruned in [".3", ".4"] {
            assert!(!name(pruned).exists(), "{pruned} is above the limit");
        }
    }

    #[test]
    fn credentials_in_urls_are_redacted_wherever_they_sit_in_a_line() {
        let line = r#"{"url.full":"ws://h/ws?orchestrationProtocol=2&wsTicket=abc.def&x=1","q":"dpop=zzz","n":"awsTicket=keep"}"#;
        assert_eq!(
            redact(line),
            r#"{"url.full":"ws://h/ws?orchestrationProtocol=2&wsTicket=<redacted>&x=1","q":"dpop=<redacted>","n":"awsTicket=keep"}"#
        );
    }

    #[test]
    fn records_are_redacted_before_they_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path(), 1 << 20, 3, 60_000);
        let sink = Sink::open(&settings).unwrap();
        sink.push(&json!({"attributes": {"url.query": "?wsTicket=secret&a=b"}}));
        sink.close();
        let text = read(&settings.path);
        assert!(text.contains("wsTicket=<redacted>&a=b"), "{text}");
        assert!(!text.contains("secret"));
    }

    #[test]
    fn the_window_flushes_and_the_threshold_flushes_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path(), 1 << 20, 3, 60_000);
        let sink = Sink::open(&settings).unwrap();
        for index in 0..FLUSH_THRESHOLD - 1 {
            sink.push(&json!({"n": index}));
        }
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            sink.buffered(),
            FLUSH_THRESHOLD - 1,
            "below the threshold nothing is written"
        );
        assert_eq!(read(&settings.path), "");
        sink.push(&json!({"n": FLUSH_THRESHOLD}));
        let end = Instant::now() + Duration::from_secs(5);
        while sink.buffered() > 0 && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
        sink.close();
        assert_eq!(read(&settings.path).lines().count(), FLUSH_THRESHOLD);

        let windowed = tempfile::tempdir().unwrap();
        let settings = self::settings(windowed.path(), 1 << 20, 3, 50);
        let sink = Sink::open(&settings).unwrap();
        sink.push(&json!({"n": 1}));
        let end = Instant::now() + Duration::from_secs(5);
        while read(&settings.path).is_empty() && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(read(&settings.path), "{\"n\":1}\n");
        sink.close();
    }

    #[test]
    fn a_record_over_the_file_limit_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path(), 64, 3, 60_000);
        let sink = Sink::open(&settings).unwrap();
        sink.push(&json!({"big": "x".repeat(100)}));
        sink.push(&json!({"ok": 1}));
        sink.close();
        assert_eq!(read(&settings.path), "{\"ok\":1}\n");
    }

    #[test]
    fn one_flush_splits_records_across_files_that_each_fit() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(dir.path(), 30, 5, 60_000);
        let sink = Sink::open(&settings).unwrap();
        for n in 0..4 {
            sink.push(&json!({"k": format!("{n}{n}{n}{n}{n}{n}{n}{n}{n}{n}")}));
        }
        sink.close();
        let first = read(&settings.path);
        assert!(first.len() <= 30 && !first.is_empty(), "{first:?}");
        let mut lines = first.lines().count();
        for index in 1..=4 {
            let mut name = settings.path.clone().into_os_string();
            name.push(format!(".{index}"));
            let backup = read(Path::new(&name));
            assert!(backup.len() <= 30, "{backup:?}");
            lines += backup.lines().count();
        }
        assert_eq!(lines, 4);
    }

    #[test]
    fn invalid_limits_do_not_open() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Sink::open(&settings(dir.path(), 0, 3, 10)).is_err());
        assert!(Sink::open(&settings(dir.path(), 10, 0, 10)).is_err());
    }
}
