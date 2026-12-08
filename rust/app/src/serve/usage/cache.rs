//! Per-transcript parse cache, like Node's `usageScanCache`: a file that only grew resumes after
//! its last complete line once the bytes before that point still match, and an unterminated last
//! line is never committed. Saved under its own name so Node's cache file is never overwritten.
//! No crate fits (tokscale, splitrail and ccusage bind their caches to their own record types).

use super::transcripts::{Parsed, Parser};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const FILE_NAME: &str = "usage-scan-cache-rust-v1.json.zst";
const VERSION: u32 = 1;
const GUARD: usize = 64;
// Cap memory for invalid or unexpectedly large transcript lines.
const MAX_LINE: u64 = 16 * 1024 * 1024;
// A saved cache that is behind is still a valid resume point, so active sessions need not
// rewrite the whole file on every request.
const SAVE_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    size: u64,
    mtime: u64,
    /// Bytes of complete lines already parsed; `None` for compressed files, which never resume.
    offset: Option<u64>,
    /// Up to the last `GUARD` bytes before `offset`.
    guard: Vec<u8>,
    parser: Parser,
    pub done: Parsed,
    /// What the unterminated last line produced, valid while size and mtime match.
    pub tail: Parsed,
}

impl Entry {
    pub(super) fn current(&self, size: u64, mtime: u64) -> bool {
        self.size == size && self.mtime == mtime
    }
}

type Key = (String, PathBuf);

#[derive(Default)]
struct Store {
    files: HashMap<Key, Arc<Entry>>,
    dirty: bool,
    saved_at: Option<Instant>,
}

static STORES: Mutex<BTreeMap<PathBuf, Store>> = Mutex::new(BTreeMap::new());
static GENERATION: AtomicU64 = AtomicU64::new(0);
static WRITTEN: Mutex<u64> = Mutex::new(0);

fn with<T>(dir: &Path, f: impl FnOnce(&mut Store) -> T) -> T {
    let mut stores = STORES.lock().unwrap_or_else(|error| error.into_inner());
    let store = stores.entry(dir.to_owned()).or_insert_with(|| Store {
        files: load(dir).unwrap_or_default(),
        ..Store::default()
    });
    f(store)
}

fn load(dir: &Path) -> Option<HashMap<Key, Arc<Entry>>> {
    let file = File::open(dir.join(FILE_NAME)).ok()?;
    let reader = BufReader::new(zstd::stream::read::Decoder::new(file).ok()?);
    let (version, entries): (u32, Vec<(String, PathBuf, Entry)>) =
        serde_json::from_reader(reader).ok()?;
    (version == VERSION).then(|| {
        entries
            .into_iter()
            .map(|(provider, path, entry)| ((provider, path), Arc::new(entry)))
            .collect()
    })
}

/// Cached entries for `paths`, in order.
pub(super) fn lookup(dir: &Path, provider: &str, paths: &[&Path]) -> Vec<Option<Arc<Entry>>> {
    with(dir, |store| {
        paths
            .iter()
            .map(|path| {
                store
                    .files
                    .get(&(provider.to_owned(), path.to_path_buf()))
                    .cloned()
            })
            .collect()
    })
}

/// Stores `fresh` entries and drops entries under `root` whose files are gone.
pub(super) fn update(
    dir: &Path,
    provider: &str,
    root: &Path,
    listed: &HashSet<PathBuf>,
    fresh: Vec<(PathBuf, Arc<Entry>)>,
) {
    with(dir, |store| {
        let before = store.files.len();
        store.files.retain(|(owner, path), _| {
            owner != provider || !path.starts_with(root) || listed.contains(path)
        });
        store.dirty |= store.files.len() != before || !fresh.is_empty();
        for (path, entry) in fresh {
            store.files.insert((provider.to_owned(), path), entry);
        }
    });
}

/// Saves the cache in the background if it changed and was not saved recently.
pub(super) fn save(dir: &Path) {
    let Some(snapshot) = with(dir, |store| {
        let due = store
            .saved_at
            .is_none_or(|at| at.elapsed() >= SAVE_INTERVAL);
        (store.dirty && due).then(|| {
            store.dirty = false;
            store.saved_at = Some(Instant::now());
            store
                .files
                .iter()
                .map(|(key, entry)| (key.clone(), entry.clone()))
                .collect::<Vec<_>>()
        })
    }) else {
        return;
    };
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    let dir = dir.to_owned();
    // fire-and-forget: saving the cache must not delay the usage response; a failed save only
    // costs the next process a full scan.
    std::thread::spawn(move || {
        let mut written = WRITTEN.lock().unwrap_or_else(|error| error.into_inner());
        if *written > generation {
            return;
        }
        let entries: Vec<_> = snapshot
            .iter()
            .map(|((provider, path), entry)| (provider, path, &**entry))
            .collect();
        let write = || -> io::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            let mut encoder = zstd::stream::write::Encoder::new(&mut file, 3)?;
            serde_json::to_writer(&mut encoder, &(VERSION, entries))?;
            encoder.finish()?;
            file.persist(dir.join(FILE_NAME))?;
            Ok(())
        };
        if write().is_ok() {
            *written = generation;
        }
    });
}

/// Parses `path`, resuming from `prior` when the file only grew since it was cached.
pub(super) fn read(
    provider: &str,
    path: &Path,
    compressed: bool,
    size: u64,
    mtime: u64,
    prior: Option<&Entry>,
) -> io::Result<Entry> {
    let mut file = File::open(path)?;
    let mut entry = Entry {
        size,
        mtime,
        offset: (!compressed).then_some(0),
        guard: Vec::new(),
        parser: Parser::default(),
        done: Parsed::default(),
        tail: Parsed::default(),
    };
    let resume = prior.filter(|prior| {
        let Some(offset) = prior.offset else {
            return false;
        };
        let start = offset - prior.guard.len() as u64;
        let mut guard = vec![0; prior.guard.len()];
        !compressed
            && prior.size < size
            && offset <= size
            && file.seek(SeekFrom::Start(start)).is_ok()
            && file.read_exact(&mut guard).is_ok()
            && guard == prior.guard
    });
    if let Some(prior) = resume {
        entry.offset = prior.offset;
        entry.guard = prior.guard.clone();
        entry.parser = prior.parser.clone();
        entry.done = prior.done.clone();
    } else {
        file.seek(SeekFrom::Start(0))?;
    }
    let mut read: Box<dyn BufRead> = if compressed {
        let mut stream = zstd::stream::read::Decoder::new(file)?;
        stream.window_log_max(27)?;
        Box::new(BufReader::with_capacity(256 * 1024, stream))
    } else {
        Box::new(BufReader::with_capacity(256 * 1024, file))
    };
    let markers = Parser::markers(provider);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = match read.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(n) => n as u64,
            Err(_) => {
                entry.done.partial = true;
                // Never current, so the next scan reads the file again.
                entry.mtime = u64::MAX;
                break;
            }
        };
        let ended = line.last() == Some(&b'\n');
        if n == MAX_LINE && !ended {
            let mut skipped = n;
            let mut ended = false;
            while !ended {
                line.clear();
                match read.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => skipped += n as u64,
                }
                ended = line.last() == Some(&b'\n');
            }
            entry.done.partial = true;
            if !ended {
                break;
            }
            commit(&mut entry, skipped, &line);
            continue;
        }
        if !ended {
            let mut parser = entry.parser.clone();
            parser.line(provider, &line, &markers, &mut entry.tail);
            break;
        }
        entry
            .parser
            .line(provider, &line, &markers, &mut entry.done);
        commit(&mut entry, n, &line);
    }
    Ok(entry)
}

fn commit(entry: &mut Entry, length: u64, line: &[u8]) {
    let Some(offset) = entry.offset.as_mut() else {
        return;
    };
    *offset += length;
    if line.len() >= GUARD {
        entry.guard.clear();
    }
    entry
        .guard
        .extend_from_slice(&line[line.len().saturating_sub(GUARD)..]);
    let excess = entry.guard.len().saturating_sub(GUARD);
    entry.guard.drain(..excess);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const ROW: &str = r#"{"type":"assistant","timestamp":"2026-12-05T01:02:03.000Z","sessionId":"s","requestId":"R","message":{"id":"M","model":"m","usage":{"input_tokens":1,"output_tokens":2}}}"#;

    fn row(id: usize) -> String {
        ROW.replace("\"M\"", &format!("\"M{id}\"")) + "\n"
    }

    fn stat(path: &Path) -> (u64, u64) {
        let meta = std::fs::metadata(path).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        (meta.len(), mtime)
    }

    #[test]
    fn appended_lines_resume_and_the_unterminated_tail_is_not_committed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        let mut file = File::create(&path).unwrap();
        write!(file, "{}{}", row(1), &row(2)[..40]).unwrap();
        let (size, mtime) = stat(&path);
        let first = read("claude", &path, false, size, mtime, None).unwrap();
        assert_eq!(first.done.records.len(), 1);
        assert!(first.tail.records.is_empty());
        assert_eq!(first.offset, Some(row(1).len() as u64));

        write!(file, "{}{}", &row(2)[40..], &row(3)[..row(3).len() - 1]).unwrap();
        let (size, mtime) = stat(&path);
        let second = read("claude", &path, false, size, mtime, Some(&first)).unwrap();
        assert_eq!(second.done.records.len(), 2);
        assert_eq!(second.tail.records.len(), 1);
        assert_eq!(second.offset, Some((row(1).len() + row(2).len()) as u64));
    }

    #[test]
    fn a_rewritten_prefix_forces_a_full_reparse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        std::fs::write(&path, row(1)).unwrap();
        let (size, mtime) = stat(&path);
        let first = read("claude", &path, false, size, mtime, None).unwrap();
        std::fs::write(&path, row(7) + &row(8)).unwrap();
        let (size, mtime) = stat(&path);
        let second = read("claude", &path, false, size, mtime, Some(&first)).unwrap();
        let keys: Vec<_> = second.done.records.iter().map(|r| r.key.clone()).collect();
        assert_eq!(keys, [Some("M7:R".to_owned()), Some("M8:R".to_owned())]);
    }

    #[test]
    fn the_cache_round_trips_through_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        std::fs::write(&path, row(1)).unwrap();
        let (size, mtime) = stat(&path);
        let entry = Arc::new(read("claude", &path, false, size, mtime, None).unwrap());
        let listed = HashSet::from([path.clone()]);
        update(
            dir.path(),
            "claude",
            dir.path(),
            &listed,
            vec![(path.clone(), entry)],
        );
        save(dir.path());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let loaded = loop {
            if let Some(files) = load(dir.path()) {
                break files;
            }
            assert!(std::time::Instant::now() < deadline, "cache was not saved");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let entry = &loaded[&("claude".to_owned(), path)];
        assert!(entry.current(size, mtime));
        assert_eq!(entry.done.records.len(), 1);
    }
}
