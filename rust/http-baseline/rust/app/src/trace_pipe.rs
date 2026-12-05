use std::fs::File;
use std::io::{self, Write};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpSpan {
    pub trace_id: String,
    pub span_id: String,
    pub start: String,
    pub end: String,
    pub path: &'static str,
    pub status: u16,
}

pub fn epoch_ns(time: SystemTime) -> Option<String> {
    Some(time.duration_since(UNIX_EPOCH).ok()?.as_nanos().to_string())
}

pub type Sender = SyncSender<HttpSpan>;

pub struct TracePipe {
    pub sender: Sender,
    writer: JoinHandle<()>,
}

impl TracePipe {
    pub fn open() -> io::Result<Self> {
        let file = inherited_writer()?;
        let (sender, receiver) = mpsc::sync_channel(256);
        let writer = std::thread::Builder::new()
            .name("http-traces".into())
            .spawn(move || {
                // When the collector closes, try_send fails and requests delegate to Node.
                let _ = write_batches(file, receiver);
            })?;
        Ok(Self { sender, writer })
    }

    pub fn finish(self) {
        drop(self.sender);
        let _ = self.writer.join();
    }
}

fn write_batches(mut output: impl Write, receiver: Receiver<HttpSpan>) -> io::Result<()> {
    let mut batch = Vec::with_capacity(64);
    let mut bytes = Vec::new();
    while let Ok(first) = receiver.recv() {
        batch.push(first);
        let deadline = Instant::now() + Duration::from_millis(25);
        while batch.len() < 64 {
            match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(span) => batch.push(span),
                Err(_) => break,
            }
        }
        serde_json::to_writer(&mut bytes, &batch)?;
        bytes.push(b'\n');
        output.write_all(&bytes)?;
        batch.clear();
        bytes.clear();
    }
    output.flush()
}

#[cfg(unix)]
fn inherited_writer() -> io::Result<File> {
    use std::os::fd::FromRawFd;
    // libuv passes the fourth stdio entry as descriptor 3.
    let duplicate = unsafe { libc::dup(3) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(duplicate) })
}

#[cfg(windows)]
fn inherited_writer() -> io::Result<File> {
    use std::os::windows::io::{BorrowedHandle, RawHandle};
    // libuv supplies extra stdio through the inherited CRT descriptor table on Windows.
    let handle = unsafe { libc::get_osfhandle(3) };
    if handle == -1 || handle == -2 {
        return Err(io::Error::last_os_error());
    }
    let original = unsafe { BorrowedHandle::borrow_raw(handle as RawHandle) };
    Ok(File::from(original.try_clone_to_owned()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> HttpSpan {
        HttpSpan {
            trace_id: "a".repeat(32),
            span_id: "b".repeat(16),
            start: "1".into(),
            end: "2".into(),
            path: "/ws",
            status: 401,
        }
    }

    #[test]
    fn closing_drains_complete_batches_and_the_final_partial_batch() {
        let (tx, rx) = mpsc::sync_channel(128);
        for _ in 0..65 {
            tx.try_send(event()).unwrap();
        }
        drop(tx);
        let mut output = Vec::new();
        write_batches(&mut output, rx).unwrap();
        let sizes: Vec<_> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<Vec<serde_json::Value>>(line)
                    .unwrap()
                    .len()
            })
            .collect();
        assert_eq!(sizes, [64, 1]);
    }

    #[test]
    fn write_failure_closes_the_queue() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (tx, rx) = mpsc::sync_channel(1);
        tx.try_send(event()).unwrap();
        assert!(tx.try_send(event()).is_err());
        assert_eq!(
            write_batches(Closed, rx).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(tx.try_send(event()).is_err());
    }
}
