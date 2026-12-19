//! Sends the file contents the server asked for: small files many to a request, large files alone.

use std::io::Read;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use super::interrupt;
use super::{parse_api_error, send_blobs};
use crate::static_cas::{LocalBlob, MAX_FILE_SIZE, blob_id};

/// The server takes 250 files and 8 MiB in one request. The byte limit here is lower so that a slow connection,
/// shared by all workers, finishes each request well within the timeout and a retry is cheap.
const MAX_BATCH_FILES: usize = 250;
const MAX_BATCH_BYTES: usize = 256 * 1024;
/// Room in a request for the header line: a hash is 67 characters plus quotes and a comma.
const HASH_LINE_BYTES: usize = 70;
/// A file this large gains nothing from sharing a request, and alone it is cheap to retry.
const ALONE_BYTES: usize = 128 * 1024;
/// The server writes at most six files of a request to storage at a time, so many requests with few files each
/// finish sooner than a few full ones.
const WORKERS: usize = 32;
/// Large files are read whole, so fewer are sent at once.
const LARGE_WORKERS: usize = 8;

pub(super) struct MissingBlob<'a> {
    pub blob: &'a LocalBlob,
    pub size: usize,
}

type Job<'a, 'b> = Vec<&'b MissingBlob<'a>>;

/// The files to send alone, and the rest in batches that give each worker a similar share.
fn plan<'a, 'b>(blobs: &'b [MissingBlob<'a>]) -> (Vec<Job<'a, 'b>>, Vec<Job<'a, 'b>>) {
    let (small, large): (Vec<_>, Vec<_>) = blobs.iter().partition(|b| b.size < ALONE_BYTES);
    let per_batch = small.len().div_ceil(WORKERS).clamp(1, MAX_BATCH_FILES);
    let mut jobs = Vec::new();
    let mut batch = Vec::new();
    let mut bytes = 0;
    for blob in small {
        let cost = blob.size + HASH_LINE_BYTES;
        if batch.len() == per_batch || (!batch.is_empty() && bytes + cost > MAX_BATCH_BYTES - 2) {
            jobs.push(std::mem::take(&mut batch));
            bytes = 0;
        }
        batch.push(blob);
        bytes += cost;
    }
    if !batch.is_empty() {
        jobs.push(batch);
    }
    (large.into_iter().map(|b| vec![b]).collect(), jobs)
}

/// Reads one file again and checks that it is still the content the server was told about.
fn read_unchanged(blob: &LocalBlob) -> Result<Vec<u8>, String> {
    let path = blob.path.display();
    let mut data = Vec::new();
    blob.open()
        .and_then(|mut file| file.read_to_end(&mut data))
        .map_err(|e| format!("cannot read {path}: {e}"))?;
    if data.len() > MAX_FILE_SIZE {
        return Err(format!(
            "file {path} exceeds maximum allowed size of {MAX_FILE_SIZE} bytes"
        ));
    }
    let found = blob_id(&data);
    if found != blob.hash {
        return Err(format!(
            "file {path} changed during deploy: expected hash {}, got {found}",
            blob.hash
        ));
    }
    Ok(data)
}

enum SendError {
    /// The server would not take this request in this form.
    Refused(u16, String),
    Failed(String),
}

struct Uploader<'a> {
    agent: ureq::Agent,
    auth: Option<String>,
    files_url: String,
    /// Cleared when the server has no batch route, so the rest goes file by file.
    batches: AtomicBool,
    stop: &'a AtomicBool,
}

impl Uploader<'_> {
    /// Sends one request, retrying what is transient: 429, 5xx, dropped connections and timeouts.
    fn send(&self, method: &str, url: &str, what: &str, data: &[u8]) -> Result<(), SendError> {
        let mut last = String::new();
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(200 * (1 << attempt)));
                if self.stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            interrupt::check_interrupted();
            match send_blobs(&self.agent, method, url, self.auth.as_deref(), data) {
                Ok(()) => return Ok(()),
                Err(ureq::Error::Status(code, _)) if code == 429 || code >= 500 => {
                    last = format!("HTTP {code} uploading {what}");
                }
                Err(ureq::Error::Transport(t)) => last = format!("uploading {what}: {t}"),
                Err(e) => {
                    let code = match &e {
                        ureq::Error::Status(code, _) => *code,
                        ureq::Error::Transport(_) => 0,
                    };
                    let reason = parse_api_error(e, "AppzDev", "Upload blob").to_string();
                    return Err(SendError::Refused(code, reason));
                }
            }
        }
        Err(SendError::Failed(last))
    }

    fn one(&self, blob: &LocalBlob) -> Result<(), String> {
        let data = read_unchanged(blob)?;
        let url = format!("{}/{}", self.files_url, blob.hash);
        self.send("PUT", &url, &format!("blob {}", blob.hash), &data)
            .map_err(|(SendError::Refused(_, e) | SendError::Failed(e))| e)
    }

    fn job(&self, blobs: &[&MissingBlob]) -> Result<(), String> {
        if blobs.len() > 1 && self.batches.load(Ordering::Relaxed) {
            let hashes: Vec<&str> = blobs.iter().map(|b| b.blob.hash.as_str()).collect();
            let mut body = serde_json::to_vec(&hashes).map_err(|e| e.to_string())?;
            body.push(b'\n');
            for blob in blobs {
                body.extend_from_slice(&read_unchanged(blob.blob)?);
            }
            let what = format!("{} files", blobs.len());
            match self.send("POST", &self.files_url, &what, &body) {
                Ok(()) => return Ok(()),
                // 404 and 405 come from an API without this route. A scoped key gets 403 for any route the API
                // does not know. Sent one at a time, each file gets the real answer.
                Err(SendError::Refused(403..=405, _)) => {
                    self.batches.store(false, Ordering::Relaxed);
                }
                Err(SendError::Refused(_, e) | SendError::Failed(e)) => return Err(e),
            }
        }
        for blob in blobs {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            self.one(blob.blob)?;
        }
        Ok(())
    }
}

/// Uploads every blob in parallel. The first failure stops the rest and is returned.
pub(super) fn upload_missing(
    api_base: &str,
    deployment_id: &str,
    token: Option<&str>,
    blobs: &[MissingBlob],
) -> Result<(), String> {
    let (large, batches) = plan(blobs);
    let (next_large, next_batch) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let stop = AtomicBool::new(false);
    let first_error = Mutex::new(None::<String>);
    let uploader = Uploader {
        agent: appz_core::http::builder()
            .middleware(crate::team::middleware)
            .user_agent(super::DEPLOY_USER_AGENT)
            // The wait for a reply includes sending what the system still has buffered.
            .timeout_read(Duration::from_secs(120))
            .timeout_write(Duration::from_secs(30))
            .max_idle_connections(WORKERS)
            .max_idle_connections_per_host(WORKERS)
            .build(),
        auth: token.map(|t| format!("Bearer {t}")),
        files_url: format!("{api_base}/v0/deployments/{deployment_id}/files"),
        batches: AtomicBool::new(true),
        stop: &stop,
    };
    let drain = |jobs: &[Job], next: &AtomicUsize| {
        while !stop.load(Ordering::Relaxed) {
            let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) else {
                break;
            };
            interrupt::check_interrupted();
            if let Err(e) = uploader.job(job) {
                first_error.lock().unwrap().get_or_insert(e);
                stop.store(true, Ordering::Relaxed);
            }
        }
    };
    std::thread::scope(|s| {
        let (drain, large, batches) = (&drain, &large, &batches);
        let (next_large, next_batch) = (&next_large, &next_batch);
        for worker in 0..WORKERS.min(large.len() + batches.len()) {
            s.spawn(move || {
                if worker < LARGE_WORKERS {
                    drain(large, next_large);
                }
                drain(batches, next_batch);
            });
        }
    });
    first_error.into_inner().unwrap().map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::Arc;

    type Seen = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// Answers each request with `reply(request line, how many requests came before)`.
    fn serve(reply: impl Fn(&str, usize) -> u16 + Send + Sync + 'static) -> (String, Seen) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen: Seen = Arc::default();
        let (log, reply) = (Arc::clone(&seen), Arc::new(reply));
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let (log, reply) = (Arc::clone(&log), Arc::clone(&reply));
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            return;
                        }
                        let mut length = 0;
                        loop {
                            let mut header = String::new();
                            if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                                break;
                            }
                            if let Some(n) = header.to_lowercase().strip_prefix("content-length:") {
                                length = n.trim().parse().unwrap();
                            }
                        }
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).unwrap();
                        let request = line.trim_end_matches(" HTTP/1.1\r\n").to_string();
                        let before = {
                            let mut log = log.lock().unwrap();
                            log.push((request.clone(), body));
                            log.len() - 1
                        };
                        let status = reply(&request, before);
                        let text = r#"{"error":"mock"}"#;
                        let head = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
                            text.len()
                        );
                        if reader.get_mut().write_all(head.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (base, seen)
    }

    /// Writes files and returns each with its size.
    fn files(dir: &Path, contents: &[Vec<u8>]) -> Vec<(LocalBlob, usize)> {
        contents
            .iter()
            .enumerate()
            .map(|(i, data)| {
                let path = dir.join(format!("f{i}"));
                std::fs::write(&path, data).unwrap();
                let blob = LocalBlob {
                    hash: blob_id(data),
                    path,
                    range: None,
                };
                (blob, data.len())
            })
            .collect()
    }

    fn missing(files: &[(LocalBlob, usize)]) -> Vec<MissingBlob<'_>> {
        files
            .iter()
            .map(|(blob, size)| MissingBlob { blob, size: *size })
            .collect()
    }

    /// Every content the server received, read back through the wire format.
    fn received(seen: &Seen, sizes: &HashMap<String, usize>) -> Vec<String> {
        let mut out = Vec::new();
        for (request, body) in seen.lock().unwrap().iter() {
            if request.starts_with("PUT") {
                assert_eq!(request.rsplit('/').next().unwrap(), blob_id(body));
                out.push(blob_id(body));
                continue;
            }
            let end = body.iter().position(|b| *b == b'\n').unwrap();
            let hashes: Vec<String> = serde_json::from_slice(&body[..end]).unwrap();
            assert!(hashes.len() <= MAX_BATCH_FILES && body.len() <= MAX_BATCH_BYTES);
            let mut rest = &body[end + 1..];
            for hash in hashes {
                let (data, tail) = rest.split_at(sizes[&hash]);
                assert_eq!(blob_id(data), hash);
                rest = tail;
                out.push(hash);
            }
            assert!(rest.is_empty());
        }
        out.sort();
        out
    }

    fn expected(files: &[(LocalBlob, usize)]) -> (Vec<String>, HashMap<String, usize>) {
        let mut hashes: Vec<String> = files.iter().map(|f| f.0.hash.clone()).collect();
        hashes.sort();
        (
            hashes,
            files.iter().map(|f| (f.0.hash.clone(), f.1)).collect(),
        )
    }

    #[test]
    fn small_files_share_requests_and_large_files_go_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut contents: Vec<Vec<u8>> = (0..127).map(|i| format!("\n[{i}]\n").into()).collect();
        contents.push(Vec::new());
        contents.push(vec![7; ALONE_BYTES]);
        let files = files(dir.path(), &contents);
        let (base, seen) = serve(|_, _| 200);
        upload_missing(&base, "dpl_1", Some("t"), &missing(&files)).unwrap();
        let (hashes, sizes) = expected(&files);
        assert_eq!(received(&seen, &sizes), hashes);
        let log = seen.lock().unwrap();
        assert_eq!(log.iter().filter(|r| r.0.starts_with("PUT")).count(), 1);
        assert_eq!(
            log.iter()
                .filter(|r| r.0 == "POST /v0/deployments/dpl_1/files")
                .count(),
            WORKERS
        );
    }

    #[test]
    fn batches_stay_within_the_server_limits() {
        let blob = LocalBlob {
            hash: String::new(),
            path: "unused".into(),
            range: None,
        };
        let blobs = |count, size| -> Vec<_> {
            (0..count)
                .map(|_| MissingBlob { blob: &blob, size })
                .collect()
        };
        for (count, size) in [
            (10_000, 10),
            (3_000, 100_000),
            (3, 900_000),
            (1, 0),
            (9, ALONE_BYTES - 1),
            (2, MAX_FILE_SIZE),
        ] {
            let blobs = blobs(count, size);
            let (large, jobs) = plan(&blobs);
            assert!(large.iter().all(|j| j.len() == 1 && size >= ALONE_BYTES));
            assert_eq!(
                large.len() + jobs.iter().map(Vec::len).sum::<usize>(),
                count
            );
            for job in &jobs {
                assert!(job.len() <= MAX_BATCH_FILES);
                assert!(job.len() * (size + HASH_LINE_BYTES) + 2 <= MAX_BATCH_BYTES);
            }
        }
        assert_eq!(plan(&[]).0.len() + plan(&[]).1.len(), 0);
    }

    #[test]
    fn falls_back_to_single_uploads_when_the_api_has_no_batch_route() {
        for status in [403, 404, 405] {
            let dir = tempfile::tempdir().unwrap();
            let files = files(dir.path(), &(0..40).map(|i| vec![i; 5]).collect::<Vec<_>>());
            let (base, seen) = serve(move |r, _| if r.starts_with("POST") { status } else { 200 });
            upload_missing(&base, "dpl_1", None, &missing(&files)).unwrap();
            seen.lock().unwrap().retain(|r| r.0.starts_with("PUT"));
            let (hashes, sizes) = expected(&files);
            assert_eq!(received(&seen, &sizes), hashes);
        }
    }

    #[test]
    fn retries_transient_errors_and_reports_lasting_ones() {
        let dir = tempfile::tempdir().unwrap();
        let files = files(dir.path(), &(0..4).map(|i| vec![i; 5]).collect::<Vec<_>>());
        let (base, seen) = serve(|_, before| if before == 0 { 503 } else { 200 });
        upload_missing(&base, "dpl_1", None, &missing(&files)).unwrap();
        assert_eq!(seen.lock().unwrap().len(), files.len() + 1);

        let (base, _) = serve(|_, _| 503);
        let err = upload_missing(&base, "dpl_1", None, &missing(&files)).unwrap_err();
        assert!(err.contains("HTTP 503"), "{err}");
        let (base, _) = serve(|_, _| 409);
        let err = upload_missing(&base, "dpl_1", None, &missing(&files)).unwrap_err();
        assert!(err.contains("mock"), "{err}");
    }

    #[test]
    fn refuses_a_file_that_changed_after_the_scan() {
        let dir = tempfile::tempdir().unwrap();
        let files = files(dir.path(), &(0..20).map(|i| vec![i; 5]).collect::<Vec<_>>());
        std::fs::write(&files[3].0.path, "edited").unwrap();
        let (base, _) = serve(|_, _| 200);
        let err = upload_missing(&base, "dpl_1", None, &missing(&files)).unwrap_err();
        assert!(err.contains("changed during deploy"), "{err}");
    }

    /// Rewritten pages share one staging file, so each blob must send only its own slice.
    #[test]
    fn sends_each_slice_of_a_shared_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("staging");
        let pages: Vec<String> = (0..70).map(|i| format!("<p>{}</p>", i * i)).collect();
        std::fs::write(&path, pages.concat()).unwrap();
        let mut offset = 0;
        let files: Vec<(LocalBlob, usize)> = pages
            .iter()
            .map(|page| {
                let range = Some((offset, page.len() as u64));
                offset += page.len() as u64;
                let hash = blob_id(page.as_bytes());
                let path = path.clone();
                (LocalBlob { hash, path, range }, page.len())
            })
            .collect();
        let (hashes, sizes) = expected(&files);
        for status in [200, 404] {
            let (base, seen) = serve(move |r, _| if r.starts_with("POST") { status } else { 200 });
            upload_missing(&base, "dpl_1", None, &missing(&files)).unwrap();
            if status == 404 {
                seen.lock().unwrap().retain(|r| r.0.starts_with("PUT"));
            }
            assert_eq!(received(&seen, &sizes), hashes);
        }
    }
}
